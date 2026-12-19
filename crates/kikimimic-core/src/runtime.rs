//! The threaded runtime around the conductor: the only place real time and
//! threads exist in the core.
//!
//! Three threads, each the sole owner of what it touches:
//! - conductor: all session state; ticks every 100 ms while a session runs.
//! - asr: the recognizer (and so the GPU work of recognition).
//! - mt: the translator. One per process: llama's backend initializes once.
//!
//! Engine calls never happen on the conductor thread, so a slow decode or a
//! long translation never stalls capture draining or recording.

mod imports;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::capture::CaptureStream;
use crate::catalog::Catalog;
use crate::conductor::ledger::MtJob;
use crate::conductor::{
    AsrIn, AsrOut, Command, Conductor, Input, MtOut, Output, RecordingTarget, StartSession, POLL,
};
use crate::domain::LaneRole;
use crate::domain::{Lang, Pcm16k, Spoken};
use crate::engine::{
    AsrEngine, Diarizer, EngineRegistry, LoadRequest, MtEngine, MtRequest, Recognized,
};
use crate::event::{Event, Phase, PostProcessState, StatusView};
use crate::glossary::Keyword;
use crate::settings::Settings;
use crate::store::{ModelState, ModelStore};

/// Opens OS audio sources. Implemented per platform in `kikimimic-capture`.
pub trait CaptureBackend: Send {
    /// Start capturing `role`. Audio flows into the returned stream until the
    /// handle is dropped.
    fn open(&mut self, role: LaneRole) -> anyhow::Result<(CaptureStream, Box<dyn CaptureHandle>)>;
}

/// Keeps a source running; dropping it stops the device.
pub trait CaptureHandle: Send {
    fn poll_event(&mut self) -> Option<crate::capture::SourceEvent> {
        None
    }
    fn decide(&mut self, _decision: crate::capture::SourceDecision) {}
}

pub struct Config {
    /// `settings.toml` and the downloaded `models/` live here.
    pub data_dir: PathBuf,
    /// Also searched for model files (a checkout's `models/` in development).
    pub extra_model_dirs: Vec<PathBuf>,
    pub catalog: &'static Catalog,
    pub engines: EngineRegistry,
    pub recordings_dir: PathBuf,
    pub capture: Box<dyn CaptureBackend>,
    /// The recording directory name for a session starting now. The app
    /// supplies it so it follows the user's local clock.
    pub session_name: Box<dyn Fn() -> String + Send>,
    /// Speaker labelling for finished recordings, where the platform has one.
    pub diarizer: Option<Box<dyn Diarizer>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionMode {
    /// Microphone and system audio, recorded.
    Meeting,
    /// Microphone only, not recorded.
    FaceToFace,
}

enum Msg {
    Input(Input),
    Start(SessionMode),
    Decide(crate::capture::SourceDecision),
    Diarize(PathBuf),
    WordTiming(PathBuf),
    Import(
        imports::ImportCommand,
        Box<dyn crate::imports::AudioDecoder>,
    ),
    ImportFinished(Box<dyn crate::imports::AudioDecoder>),
    /// Free the engines, then stop; replies once both are gone.
    Shutdown(Sender<()>),
}

/// The app's handle. Cheap to clone; every call is a message to the
/// conductor thread, except settings, which this handle owns.
#[derive(Clone)]
pub struct Kikimimic {
    tx: Sender<Msg>,
    settings: Arc<Mutex<Settings>>,
    settings_path: PathBuf,
    store: ModelStore,
    imports: Arc<Mutex<crate::imports::Queue>>,
}

/// The UI's single, ordered event stream.
pub struct Events(Receiver<Event>);

impl Iterator for Events {
    type Item = Event;
    fn next(&mut self) -> Option<Event> {
        self.0.recv().ok()
    }
}

impl Events {
    /// Wait at most `timeout` for the next event.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Event> {
        self.0.recv_timeout(timeout).ok()
    }
}

impl Kikimimic {
    pub fn start(config: Config) -> (Self, Events) {
        let imports = Arc::new(Mutex::new(crate::imports::Queue::load(
            config.data_dir.join("imports.json"),
        )));
        let settings_path = config.data_dir.join("settings.toml");
        let settings = Settings::load(&settings_path, config.catalog);
        let store = ModelStore::new(
            config.catalog,
            config.data_dir.join("models"),
            config.extra_model_dirs,
        );
        let (tx, rx) = mpsc::channel();
        let (events_tx, events_rx) = mpsc::channel();
        let conductor = Conductor::new(settings.languages.clone(), settings.glossary.clone());
        let settings = Arc::new(Mutex::new(settings));
        let models = Models {
            store: store.clone(),
            engines: config.engines,
            settings: Arc::clone(&settings),
        };
        let asr_tx = spawn_asr(models.clone(), tx.clone());
        let mt_tx = spawn_mt(models, tx.clone());
        let shell = Shell {
            conductor,
            capture: config.capture,
            handles: Vec::new(),
            recordings_dir: config.recordings_dir,
            session_name: config.session_name,
            events: events_tx,
            asr: asr_tx,
            mt: mt_tx,
            epoch: Instant::now(),
            diarizer: config.diarizer.map(|d| Arc::new(Mutex::new(d))),
            postprocessing: Arc::new(AtomicBool::new(false)),
            languages: Arc::clone(&settings),
            store: store.clone(),
            imports: Arc::clone(&imports),
            import_worker_running: false,
            tx: tx.clone(),
        };
        thread::Builder::new()
            .name("kikimimic-conductor".into())
            .spawn(move || shell.run(rx))
            .expect("spawn the conductor thread");
        (
            Self {
                tx,
                settings,
                settings_path,
                store,
                imports,
            },
            Events(events_rx),
        )
    }

    /// Ignored while a session is running. A failure (no model, no device)
    /// arrives as `Status` with `Phase::Error`.
    pub fn start_session(&self, mode: SessionMode) {
        let _ = self.tx.send(Msg::Start(mode));
    }

    /// Idempotent. `Status(Idle)` follows once translations have drained.
    pub fn stop_session(&self) {
        let _ = self.tx.send(Msg::Input(Input::Command(Command::Stop)));
    }

    /// Answer a `Event::Source` question (follow the new output device?).
    pub fn decide_source(&self, decision: crate::capture::SourceDecision) {
        let _ = self.tx.send(Msg::Decide(decision));
    }

    /// Free the loaded models and stop the runtime; every later call is a
    /// no-op. Call before the process exits: ggml's Metal backend aborts in
    /// its static destructor when a model is still alive at `exit`.
    pub fn shutdown(&self) {
        let (done_tx, done_rx) = mpsc::channel();
        if self.tx.send(Msg::Shutdown(done_tx)).is_ok() {
            // ponytail: a bounded wait, so a long clip mid-recognition cannot
            // hang quitting; the abort can still happen past it.
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        }
    }

    /// Label who spoke in a finished recording, then re-recognize the lines
    /// two speakers share. Refused while a session runs. Progress arrives as
    /// `Event::PostProcess`.
    pub fn diarize(&self, recording: PathBuf) {
        let _ = self.tx.send(Msg::Diarize(recording));
    }

    /// Generate separate re-recognized word estimates using the selected,
    /// installed engine. Shares exclusion with live sessions and diarization.
    pub fn generate_word_timing(&self, recording: PathBuf) {
        let _ = self.tx.send(Msg::WordTiming(recording));
    }

    pub fn settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    /// Validate, persist, and apply. A change of spoken languages also moves
    /// a default recognizer to the new languages' default. Languages and glossary take effect from
    /// the next utterance; a different recognition model from the next
    /// session, a different translation model from the next sentence.
    pub fn update_settings(&self, new: Settings) -> Result<(), String> {
        let new = new.follow_language_default(&self.settings.lock().unwrap(), self.store.catalog());
        new.validate(self.store.catalog())?;
        new.save(&self.settings_path)?;
        let old = std::mem::replace(&mut *self.settings.lock().unwrap(), new.clone());
        if old.languages != new.languages {
            let _ = self.tx.send(Msg::Input(Input::Command(Command::SetPolicy(
                new.languages,
            ))));
        }
        if old.glossary != new.glossary {
            let _ = self.tx.send(Msg::Input(Input::Command(Command::SetGlossary(
                new.glossary,
            ))));
        }
        Ok(())
    }

    pub fn models(&self) -> &ModelStore {
        &self.store
    }
}

/// What the engine threads need to (re)load the model the settings name.
#[derive(Clone)]
struct Models {
    store: ModelStore,
    engines: EngineRegistry,
    settings: Arc<Mutex<Settings>>,
}

impl Models {
    fn wanted_asr(&self) -> String {
        self.settings.lock().unwrap().asr_model.clone()
    }

    fn wanted_keywords(&self) -> Vec<Keyword> {
        self.settings.lock().unwrap().glossary.keywords()
    }

    fn wanted_mt(&self) -> Option<String> {
        self.settings.lock().unwrap().mt_model.clone()
    }

    fn load_asr(&self, id: &str) -> Result<Box<dyn AsrEngine>, String> {
        let entry = self
            .store
            .catalog()
            .get(id)
            .ok_or_else(|| format!("unknown model: {id}"))?;
        let files = self.store.resolve(id)?;
        self.engines
            .load_asr(&LoadRequest {
                entry,
                files: &files,
            })
            .map_err(|e| format!("{e:#}"))
    }

    fn load_mt(&self, id: &str) -> Result<Box<dyn MtEngine>, String> {
        let entry = self
            .store
            .catalog()
            .get(id)
            .ok_or_else(|| format!("unknown model: {id}"))?;
        let files = self.store.resolve(id)?;
        self.engines
            .load_mt(&LoadRequest {
                entry,
                files: &files,
            })
            .map_err(|e| format!("{e:#}"))
    }
}

struct Shell {
    conductor: Conductor,
    capture: Box<dyn CaptureBackend>,
    handles: Vec<Box<dyn CaptureHandle>>,
    recordings_dir: PathBuf,
    session_name: Box<dyn Fn() -> String + Send>,
    events: Sender<Event>,
    asr: Sender<AsrWork>,
    mt: Sender<MtWork>,
    epoch: Instant,
    diarizer: Option<Arc<Mutex<Box<dyn Diarizer>>>>,
    /// A recording is being diarized; sessions wait for it.
    postprocessing: Arc<AtomicBool>,
    languages: Arc<Mutex<Settings>>,
    store: ModelStore,
    imports: Arc<Mutex<crate::imports::Queue>>,
    import_worker_running: bool,
    tx: Sender<Msg>,
}

impl Shell {
    fn run(mut self, rx: Receiver<Msg>) {
        let initial = self.imports.lock().unwrap().view.clone();
        if !initial.jobs.is_empty() || initial.error.is_some() {
            let _ = self.events.send(Event::Imports(initial));
        }
        let mut next_tick = Instant::now() + POLL;
        loop {
            // Tick first when due, so a steady stream of engine answers can
            // never starve capture draining.
            if Instant::now() >= next_tick {
                next_tick = Instant::now() + POLL;
                if !self.conductor.is_idle() {
                    self.handle(Input::Tick);
                }
                for handle in &mut self.handles {
                    while let Some(event) = handle.poll_event() {
                        let _ = self.events.send(Event::Source(event));
                    }
                }
            }
            let wait = next_tick.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(Msg::Input(input)) => self.handle(input),
                Ok(Msg::Start(mode)) => {
                    if let Some(start) = self.open_session(mode) {
                        self.handle(Input::Command(Command::Start(start)));
                    }
                }
                Ok(Msg::Diarize(dir)) => self.diarize(dir),
                Ok(Msg::WordTiming(dir)) => self.word_timing(dir),
                Ok(Msg::Import(command, decoder)) => self.import(command, decoder),
                Ok(Msg::ImportFinished(decoder)) => {
                    self.import_worker_running = false;
                    self.postprocessing.store(false, Ordering::SeqCst);
                    let _ = self
                        .events
                        .send(Event::Imports(self.imports.lock().unwrap().view.clone()));
                    let pending = {
                        let q = self.imports.lock().unwrap();
                        q.view.error.is_none()
                            && !q.stop.load(Ordering::SeqCst)
                            && q.view
                                .jobs
                                .iter()
                                .any(|j| j.state == crate::imports::ImportState::Pending)
                    };
                    if pending {
                        self.import(
                            imports::ImportCommand::Resume {
                                retry_failed: false,
                            },
                            decoder,
                        );
                    }
                }
                Ok(Msg::Decide(decision)) => {
                    for handle in &mut self.handles {
                        handle.decide(decision.clone());
                    }
                }
                Ok(Msg::Shutdown(done)) => {
                    let (asr_tx, asr_rx) = mpsc::channel();
                    let (mt_tx, mt_rx) = mpsc::channel();
                    let _ = self.asr.send(AsrWork::Shutdown(asr_tx));
                    let _ = self.mt.send(MtWork::Shutdown(mt_tx));
                    let _ = (asr_rx.recv(), mt_rx.recv());
                    let _ = done.send(());
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn handle(&mut self, input: Input) {
        let now = self.epoch.elapsed();
        for output in self.conductor.handle(now, input) {
            self.execute(output);
        }
    }

    fn open_session(&mut self, mode: SessionMode) -> Option<StartSession> {
        if !self.conductor.is_idle() {
            return None;
        }
        if self.postprocessing.load(Ordering::SeqCst) {
            return self.refuse("another recording operation is still running".into());
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        let _ = self.asr.send(AsrWork::Ensure(reply_tx));
        let cadence = match reply_rx.recv() {
            Ok(Ok(cadence)) => cadence,
            Ok(Err(message)) => return self.refuse(message),
            Err(_) => return self.refuse("the speech engine stopped".into()),
        };
        let roles: &[LaneRole] = match mode {
            SessionMode::Meeting => &[LaneRole::Mic, LaneRole::System],
            SessionMode::FaceToFace => &[LaneRole::Mic],
        };
        let mut lanes = Vec::new();
        let mut unavailable = Vec::new();
        for role in roles {
            match self.capture.open(*role) {
                Ok((stream, handle)) => {
                    lanes.push((*role, stream));
                    self.handles.push(handle);
                }
                Err(e) => unavailable.push(crate::event::Notice::SourceUnavailable {
                    role: *role,
                    reason: format!("{e:#}"),
                }),
            }
        }
        if lanes.is_empty() {
            return self.refuse("no audio source could be opened".into());
        }
        if !unavailable.is_empty() {
            let _ = self.events.send(Event::Status(StatusView {
                phase: Phase::Idle,
                notices: unavailable,
                recording_dir: None,
            }));
        }
        let recording = (mode == SessionMode::Meeting
            || self.languages.lock().unwrap().save_face_to_face)
            .then(|| RecordingTarget {
                base: self.recordings_dir.clone(),
                name: (self.session_name)(),
            });
        Some(StartSession {
            lanes,
            recording,
            cadence,
        })
    }

    fn word_timing(&mut self, dir: PathBuf) {
        let event = |state| Event::WordTiming {
            recording: dir.clone(),
            state,
        };
        if !self.conductor.is_idle() || self.postprocessing.swap(true, Ordering::SeqCst) {
            let _ = self.events.send(event(PostProcessState::Failed {
                message: "Stop the session or wait for recording post-processing first".into(),
            }));
            return;
        }
        let (asr, events, busy) = (
            self.asr.clone(),
            self.events.clone(),
            self.postprocessing.clone(),
        );
        let base = self.recordings_dir.clone();
        let selected = self.languages.lock().unwrap().asr_model.clone();
        let model = self
            .store
            .catalog()
            .word_timing_asr(&selected, |id| {
                self.store.state(id) == Ok(ModelState::Ready)
            })
            .to_string();
        let requested = dir.clone();
        let _ = events.send(event(PostProcessState::Running));
        let spawn = thread::Builder::new()
            .name("kikimimic-words".into())
            .spawn(move || {
                let result = crate::library::resolve_recording(&base, &dir).and_then(|dir| {
                    crate::word_timing::generate(&dir, &model, |samples, lang| {
                        let (reply, answer) = mpsc::channel();
                        asr.send(AsrWork::Words(
                            samples.to_vec(),
                            lang.map(str::to_string),
                            model.clone(),
                            reply,
                        ))
                        .map_err(|_| anyhow::anyhow!("the speech engine stopped"))?;
                        answer.recv()?.map_err(anyhow::Error::msg)
                    })
                });
                busy.store(false, Ordering::SeqCst);
                let state = match result {
                    Ok(_) => PostProcessState::Done,
                    Err(e) => PostProcessState::Failed {
                        message: format!("{e:#}"),
                    },
                };
                let _ = events.send(Event::WordTiming {
                    recording: dir,
                    state,
                });
            });
        if let Err(e) = spawn {
            self.postprocessing.store(false, Ordering::SeqCst);
            let _ = self.events.send(Event::WordTiming {
                recording: requested,
                state: PostProcessState::Failed {
                    message: e.to_string(),
                },
            });
        }
    }

    fn diarize(&mut self, dir: PathBuf) {
        let failed = |message: &str| Event::PostProcess {
            recording: dir.clone(),
            state: PostProcessState::Failed {
                message: message.into(),
            },
        };
        let Some(diarizer) = self.diarizer.clone() else {
            let _ = self.events.send(failed(
                "speaker labelling is not available on this platform",
            ));
            return;
        };
        if !self.conductor.is_idle() || self.postprocessing.swap(true, Ordering::SeqCst) {
            let _ = self
                .events
                .send(failed("stop the session (or the running labelling) first"));
            return;
        }
        let (asr, mt, events) = (self.asr.clone(), self.mt.clone(), self.events.clone());
        let busy = Arc::clone(&self.postprocessing);
        let spoken = self.languages.lock().unwrap().languages.spoken.clone();
        thread::Builder::new()
            .name("kikimimic-postprocess".into())
            .spawn(move || {
                let _ = events.send(Event::PostProcess {
                    recording: dir.clone(),
                    state: PostProcessState::Running,
                });
                let state = match postprocess(&dir, &diarizer, &asr, &mt, &spoken) {
                    Ok(()) => PostProcessState::Done,
                    Err(e) => PostProcessState::Failed {
                        message: format!("{e:#}"),
                    },
                };
                busy.store(false, Ordering::SeqCst);
                let _ = events.send(Event::PostProcess {
                    recording: dir,
                    state,
                });
            })
            .expect("spawn the post-processing thread");
    }

    fn refuse(&mut self, message: String) -> Option<StartSession> {
        self.handles.clear();
        let _ = self.events.send(Event::Status(StatusView {
            phase: Phase::Error { message },
            notices: Vec::new(),
            recording_dir: None,
        }));
        None
    }

    fn execute(&mut self, output: Output) {
        match output {
            Output::Emit(event) => {
                let _ = self.events.send(event);
            }
            Output::Asr(work) => {
                let _ = self.asr.send(AsrWork::Run(work));
            }
            Output::Mt(job) => {
                let _ = self.mt.send(MtWork::Job(job));
            }
            Output::ReleaseCapture => self.handles.clear(),
        }
    }
}

enum AsrWork {
    Words(
        Vec<f32>,
        Option<String>,
        String,
        Sender<Result<Vec<crate::word_timing::Word>, String>>,
    ),
    ImportEnsure(Settings, Sender<Result<(), String>>),
    ImportClip(Pcm16k, Settings, Sender<Result<Vec<Recognized>, String>>),
    Run(AsrIn),
    /// Make sure the model the settings name is loaded; reply with its cadence.
    Ensure(Sender<Result<Duration, String>>),
    /// Recognize one clip outside any session (post-processing).
    Clip(Pcm16k, Spoken, Sender<Result<Vec<Recognized>, String>>),
    /// Drop the model and exit the thread, then reply.
    Shutdown(Sender<()>),
}

fn spawn_asr(models: Models, tx: Sender<Msg>) -> Sender<AsrWork> {
    let (work_tx, work_rx) = mpsc::channel::<AsrWork>();
    thread::Builder::new()
        .name("kikimimic-asr".into())
        .spawn(move || {
            let mut loaded: Option<Loaded> = None;
            for work in work_rx {
                let work = match work {
                    AsrWork::Words(audio, lang, model, reply) => {
                        let result = ensure_model(&models, &mut loaded, model).and_then(|e| {
                            e.word_timing(&audio, lang.as_deref())
                                .map_err(|e| format!("{e:#}"))
                        });
                        let _ = reply.send(result);
                        continue;
                    }
                    AsrWork::ImportEnsure(settings, reply) => {
                        let _ = reply.send(
                            imports::ensure_import(&models, &mut loaded, &settings).map(|_| ()),
                        );
                        continue;
                    }
                    AsrWork::ImportClip(audio, settings, reply) => {
                        let result = imports::ensure_import(&models, &mut loaded, &settings)
                            .and_then(|e| {
                                e.transcribe_clip(&audio, &settings.languages.spoken)
                                    .map_err(|e| format!("{e:#}"))
                            });
                        let _ = reply.send(result);
                        continue;
                    }
                    AsrWork::Ensure(reply) => {
                        let _ = reply.send(ensure(&models, &mut loaded).map(|e| e.cadence()));
                        continue;
                    }
                    AsrWork::Clip(audio, langs, reply) => {
                        let result = ensure(&models, &mut loaded).and_then(|e| {
                            e.transcribe_clip(&audio, &langs)
                                .map_err(|e| format!("{e:#}"))
                        });
                        let _ = reply.send(result);
                        continue;
                    }
                    AsrWork::Shutdown(done) => {
                        drop(loaded.take());
                        let _ = done.send(());
                        return;
                    }
                    AsrWork::Run(work) => work,
                };
                // A session only starts after Ensure succeeded.
                let Some(current) = loaded.as_mut() else {
                    continue;
                };
                // Read per decode, so a glossary edit applies from the next one.
                current.listen_for(models.wanted_keywords());
                let engine = &mut current.engine;
                let err = |e: anyhow::Error| format!("{e:#}");
                let answer = match work {
                    AsrIn::Open(lane) => {
                        engine.open_lane(lane);
                        continue;
                    }
                    AsrIn::Audio(lane, audio) => {
                        engine.push(lane, &audio);
                        continue;
                    }
                    AsrIn::Step(lane, langs) => {
                        AsrOut::Stepped(lane, engine.step(lane, &langs).map_err(err))
                    }
                    AsrIn::Finish(lane, langs) => {
                        AsrOut::Finished(lane, engine.finish(lane, &langs).map_err(err))
                    }
                };
                if tx.send(Msg::Input(Input::Asr(answer))).is_err() {
                    return;
                }
            }
        })
        .expect("spawn the ASR thread");
    work_tx
}

/// The loaded recognizer and the keywords it was last given.
struct Loaded {
    id: String,
    engine: Box<dyn AsrEngine>,
    keywords: Vec<Keyword>,
}

impl Loaded {
    fn listen_for(&mut self, keywords: Vec<Keyword>) {
        if keywords != self.keywords {
            self.engine.set_keywords(&keywords);
            self.keywords = keywords;
        }
    }
}

/// The recognizer the settings name, loading or replacing it first.
fn ensure<'a>(
    models: &Models,
    loaded: &'a mut Option<Loaded>,
) -> Result<&'a mut Box<dyn AsrEngine>, String> {
    let wanted = models.wanted_asr();
    ensure_model(models, loaded, wanted)
}

fn ensure_model<'a>(
    models: &Models,
    loaded: &'a mut Option<Loaded>,
    wanted: String,
) -> Result<&'a mut Box<dyn AsrEngine>, String> {
    if loaded.as_ref().is_none_or(|l| l.id != wanted) {
        *loaded = None;
        *loaded = Some(Loaded {
            id: wanted.clone(),
            engine: models.load_asr(&wanted)?,
            keywords: Vec::new(),
        });
    }
    let current = loaded.as_mut().expect("loaded above");
    current.listen_for(models.wanted_keywords());
    Ok(&mut current.engine)
}

enum MtWork {
    Import {
        job: MtJob,
        settings: Settings,
        reply: Sender<Result<String, String>>,
    },
    Job(MtJob),
    /// Translate outside the session's queue (post-processing).
    Direct {
        text: String,
        source: Option<Lang>,
        target: Lang,
        reply: Sender<Result<String, String>>,
    },
    /// Drop the model and exit the thread, then reply.
    Shutdown(Sender<()>),
}

fn spawn_mt(models: Models, tx: Sender<Msg>) -> Sender<MtWork> {
    let (job_tx, job_rx) = mpsc::channel::<MtWork>();
    thread::Builder::new()
        .name("kikimimic-mt".into())
        .spawn(move || {
            let mut loaded: Option<(String, Box<dyn MtEngine>)> = None;
            for work in job_rx {
                let job = match work {
                    MtWork::Import {
                        job,
                        settings,
                        reply,
                    } => {
                        let _ = reply.send(translate_with(
                            &models,
                            &mut loaded,
                            &job,
                            settings.mt_model,
                        ));
                        continue;
                    }
                    MtWork::Shutdown(done) => {
                        drop(loaded.take());
                        let _ = done.send(());
                        return;
                    }
                    MtWork::Job(job) => job,
                    MtWork::Direct {
                        text,
                        source,
                        target,
                        reply,
                    } => {
                        let job = MtJob {
                            id: crate::domain::UtteranceId(0),
                            lane: crate::domain::LaneLabel::new(crate::domain::LaneRole::Mic, 1),
                            text,
                            source,
                            target,
                            context: Vec::new(),
                            terms: Vec::new(),
                        };
                        let _ = reply.send(translate(&models, &mut loaded, &job));
                        continue;
                    }
                };
                let result = translate(&models, &mut loaded, &job);
                if tx
                    .send(Msg::Input(Input::Mt(MtOut { id: job.id, result })))
                    .is_err()
                {
                    return;
                }
            }
        })
        .expect("spawn the MT thread");
    job_tx
}

/// Translate one job with the model the settings name, (re)loading it first
/// when the choice changed.
fn translate(
    models: &Models,
    loaded: &mut Option<(String, Box<dyn MtEngine>)>,
    job: &MtJob,
) -> Result<String, String> {
    translate_with(models, loaded, job, models.wanted_mt())
}

fn translate_with(
    models: &Models,
    loaded: &mut Option<(String, Box<dyn MtEngine>)>,
    job: &MtJob,
    wanted: Option<String>,
) -> Result<String, String> {
    let wanted = wanted.ok_or("no translation model is selected")?;
    if loaded.as_ref().is_none_or(|(id, _)| *id != wanted) {
        // Drop the old model before loading the next: two may not fit in memory.
        *loaded = None;
        let engine = models
            .load_mt(&wanted)
            .map_err(|e| format!("translator unavailable: {e}"))?;
        *loaded = Some((wanted, engine));
    }
    let (_, engine) = loaded.as_mut().expect("loaded above");
    engine
        .translate(&MtRequest {
            text: &job.text,
            source: job.source.as_ref(),
            target: &job.target,
            context: &job.context,
            terms: &job.terms,
        })
        .map_err(|e| format!("{e:#}"))
}

/// Diarize `dir`, then split shared lines with the session engines. Runs on
/// its own thread; the engine threads serve it between nothing else, since
/// sessions are refused meanwhile.
fn postprocess(
    dir: &std::path::Path,
    diarizer: &Mutex<Box<dyn Diarizer>>,
    asr: &Sender<AsrWork>,
    mt: &Sender<MtWork>,
    spoken: &Spoken,
) -> anyhow::Result<()> {
    let mix = dir.join("mix.wav");
    anyhow::ensure!(mix.exists(), "{} has no mix.wav", dir.display());
    let out = dir.join("postprocess");
    anyhow::ensure!(
        !out.is_symlink(),
        "postprocess directory cannot be a symlink"
    );
    std::fs::create_dir_all(&out)?;
    let written = out.join(".nemotron.rttm.tmp");
    diarizer.lock().unwrap().diarize(&mix, &written)?;
    crate::postprocess::install_rttm(dir, &written)?;
    crate::postprocess::split(
        dir,
        |samples, lang| {
            let langs = match lang.and_then(|l| Lang::parse(l).ok()) {
                Some(l) => Spoken::One(l),
                None => spoken.clone(),
            };
            let (reply, answer) = mpsc::channel();
            asr.send(AsrWork::Clip(
                Pcm16k::assume_16k(samples.to_vec()),
                langs,
                reply,
            ))
            .map_err(|_| anyhow::anyhow!("the speech engine stopped"))?;
            let heard = answer.recv()?.map_err(anyhow::Error::msg)?;
            Ok(crate::asr::Hypothesis {
                text: heard
                    .iter()
                    .map(|u| u.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                start_ms: 0,
                end_ms: 0,
                lang: heard
                    .iter()
                    .find_map(|u| u.lang.as_ref())
                    .map(|l| l.as_str().to_string()),
            })
        },
        |text, source, target| {
            let (reply, answer) = mpsc::channel();
            mt.send(MtWork::Direct {
                text: text.to_string(),
                source: source.and_then(|l| Lang::parse(l).ok()),
                target: Lang::parse(target).ok()?,
                reply,
            })
            .ok()?;
            answer.recv().ok()?.ok()
        },
    )
}
