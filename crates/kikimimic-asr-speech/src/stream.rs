//! Haas-ja v1.5 as a natively streaming [`AsrEngine`]: libspeech settles text
//! as audio arrives, and Silero VAD says where one utterance ends.

use std::collections::HashMap;
use std::ffi::{c_void, CStr};
use std::time::Duration;

use anyhow::{Context, Result};
use kikimimic_asr_whisper::SileroVad;
use kikimimic_core::asr::{SpeechDetector, WindowTranscriber};
use kikimimic_core::domain::{LaneId, Lang, Pcm16k, Spoken, StreamMs};
use kikimimic_core::engine::{AsrEngine, AsrStep, Recognized};
use kikimimic_core::glossary::Keyword;

use super::{Api, SpeechModel, LANG, OPT_KEYWORDS, SAMPLE_RATE, SPEECH_OK};

/// Samples of 16 kHz audio.
const MS: usize = 16;

/// Silence after speech that ends an utterance. Longer than the model's
/// 160 ms chunk and 640 ms right context, so the words are settled by then.
pub const TRAILING_SILENCE: usize = 800 * MS;
/// Audio without speech that is dropped rather than recognized.
pub const SILENCE_DROP: usize = 1000 * MS;
/// An utterance is cut here even mid-speech, to keep each one a unit the
/// translator and the transcript can use. Longer than a window engine's
/// 15 s: a cut loses the stream's context, and a longer stream costs no more.
pub const MAX_UTTERANCE: usize = 30_000 * MS;

#[derive(Debug, PartialEq, Eq)]
pub enum Cut {
    /// Keep listening.
    None,
    /// Nothing was said: forget the audio.
    Silence,
    /// An utterance spoken over `start..end` of the audio has ended.
    Utterance { start: usize, end: usize },
}

/// `speech`: the VAD's regions over the `len` samples since the last cut.
pub fn cut(speech: &[(usize, usize)], len: usize) -> Cut {
    match (speech.first(), speech.last()) {
        (Some(&(start, _)), Some(&(_, end))) if end + TRAILING_SILENCE <= len => {
            Cut::Utterance { start, end }
        }
        (Some(&(start, _)), _) if len >= MAX_UTTERANCE => Cut::Utterance { start, end: len },
        (None, _) if len >= SILENCE_DROP => Cut::Silence,
        _ => Cut::None,
    }
}

/// One libspeech transcription of one utterance's audio.
struct Stream {
    handle: *mut c_void,
    api: Api,
}

// Used only from the thread that owns the engine.
unsafe impl Send for Stream {}

impl Stream {
    /// Streams with the model's checkpoint chunk (160 ms) and right context.
    fn start(model: &SpeechModel) -> Result<Self> {
        let api = model.api;
        let mut req = std::ptr::null_mut();
        let status = unsafe { (api.request_new)(model.model, &mut req) };
        if status != SPEECH_OK {
            return Err(api.error("create request", status));
        }
        let mut handle = std::ptr::null_mut();
        let status = unsafe {
            match &model.keywords {
                Some(k) => match (api.set_string)(req, OPT_KEYWORDS, k.as_ptr()) {
                    SPEECH_OK => (api.stream_start)(req, SAMPLE_RATE, &mut handle),
                    failed => failed,
                },
                None => (api.stream_start)(req, SAMPLE_RATE, &mut handle),
            }
        };
        unsafe { (api.request_free)(req) };
        if status != SPEECH_OK || handle.is_null() {
            return Err(api.error("start streaming", status));
        }
        Ok(Self { handle, api })
    }

    fn push(&mut self, samples: &[f32]) -> Result<()> {
        let status =
            unsafe { (self.api.stream_push)(self.handle, samples.as_ptr(), samples.len()) };
        if status != SPEECH_OK {
            return Err(self.api.error("push audio", status));
        }
        Ok(())
    }

    /// Text that later audio will not change. Each is a prefix of the next.
    fn settled(&self) -> String {
        unsafe { text((self.api.stream_text)(self.handle)) }
    }

    /// The whole utterance's text, which the settled text is a prefix of.
    fn end(self) -> Result<String> {
        let status = unsafe { (self.api.stream_end)(self.handle) };
        if status != SPEECH_OK {
            return Err(self.api.error("end streaming", status));
        }
        let result = unsafe { (self.api.stream_result)(self.handle) };
        anyhow::ensure!(!result.is_null(), "streaming produced no result");
        Ok(unsafe { text((self.api.result_text)(result)) })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { (self.api.stream_free)(self.handle) };
    }
}

unsafe fn text(p: *const std::ffi::c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        CStr::from_ptr(p).to_string_lossy().into_owned()
    }
}

/// Audio since the lane's last cut and the stream recognizing it.
#[derive(Default)]
struct Lane {
    stream: Option<Stream>,
    audio: Vec<f32>,
    /// Lane samples before `audio[0]`.
    offset: usize,
    /// How much of `audio` the stream has.
    sent: usize,
    /// Bytes of the stream's text already handed out as committed.
    said: usize,
}

impl Lane {
    fn feed(&mut self, model: &SpeechModel) -> Result<&mut Stream> {
        if self.stream.is_none() {
            self.stream = Some(Stream::start(model)?);
        }
        let stream = self.stream.as_mut().expect("just started");
        stream.push(&self.audio[self.sent..])?;
        self.sent = self.audio.len();
        Ok(stream)
    }

    /// The text since `said`, which becomes said.
    fn take_new(&mut self, text: &str) -> String {
        let new = text.get(self.said..).unwrap_or_default().to_string();
        self.said = text.len();
        new
    }

    /// Ends the stream as the utterance spoken over `start..end` of `audio`,
    /// and starts listening after it.
    fn close(&mut self, start: usize, end: usize) -> Result<AsrStep> {
        let text = match self.stream.take() {
            Some(s) => s.end()?,
            None => String::new(),
        };
        let committed_delta = self.take_new(&text);
        let ms = |samples: usize| StreamMs(((self.offset + samples) / MS) as u64);
        let text = text.trim();
        let utterance = (!text.is_empty()).then(|| Recognized {
            text: text.to_string(),
            start: ms(start),
            end: ms(end),
            lang: Lang::parse(LANG).ok(),
        });
        self.drop_audio(end);
        Ok(AsrStep {
            committed_delta,
            volatile: String::new(),
            utterance,
        })
    }

    fn drop_audio(&mut self, upto: usize) {
        self.stream = None;
        self.audio.drain(..upto);
        self.offset += upto;
        self.sent = 0;
        self.said = 0;
    }
}

/// One Haas-ja v1.5 model and Silero VAD serving every lane, each lane with
/// its own stream. Lanes drop first: their streams must go before the model.
pub struct StreamingHaas {
    lanes: HashMap<LaneId, Lane>,
    vad: SileroVad,
    model: SpeechModel,
}

impl StreamingHaas {
    pub fn load(asr_model: &std::path::Path, vad_model: &str) -> Result<Self> {
        Ok(Self {
            lanes: HashMap::new(),
            vad: SileroVad::load(vad_model)?,
            model: SpeechModel::load(asr_model)?,
        })
    }
}

impl AsrEngine for StreamingHaas {
    fn cadence(&self) -> Duration {
        Duration::from_millis(160)
    }

    fn open_lane(&mut self, lane: LaneId) {
        self.lanes.insert(lane, Lane::default());
    }

    fn push(&mut self, lane: LaneId, audio: &Pcm16k) {
        self.lanes
            .entry(lane)
            .or_default()
            .audio
            .extend_from_slice(audio.as_slice());
    }

    fn step(&mut self, lane: LaneId, _langs: &Spoken) -> Result<Option<AsrStep>> {
        let Some(lane) = self.lanes.get_mut(&lane) else {
            return Ok(None);
        };
        let settled = lane.feed(&self.model)?.settled();
        // ponytail: VAD re-reads up to MAX_UTTERANCE of audio each step;
        // keep a running position if that ever shows in a profile.
        let speech = self.vad.speech_segments(&lane.audio)?;
        let len = lane.audio.len();
        let step = match cut(&speech, len) {
            Cut::Utterance { start, end } => lane.close(start, end)?,
            // The VAD heard nothing, the model did: keep the words.
            Cut::Silence if !settled.is_empty() => lane.close(0, len)?,
            Cut::Silence => {
                lane.drop_audio(len);
                return Ok(None);
            }
            Cut::None => AsrStep {
                committed_delta: lane.take_new(&settled),
                ..AsrStep::default()
            },
        };
        Ok((step != AsrStep::default()).then_some(step))
    }

    fn finish(&mut self, lane: LaneId, _langs: &Spoken) -> Result<Vec<AsrStep>> {
        let Some(mut lane) = self.lanes.remove(&lane) else {
            return Ok(Vec::new());
        };
        let speech = self.vad.speech_segments(&lane.audio)?;
        let (Some(&(start, _)), Some(&(_, end))) = (speech.first(), speech.last()) else {
            return Ok(Vec::new());
        };
        lane.feed(&self.model)?;
        Ok(vec![lane.close(start, end)?])
    }

    fn set_keywords(&mut self, keywords: &[Keyword]) {
        self.model.set_keywords(keywords);
    }

    /// The whole clip at once, which v1.5 recognizes better than a stream.
    fn transcribe_clip(&mut self, audio: &Pcm16k, _langs: &Spoken) -> Result<Vec<Recognized>> {
        let samples = audio.as_slice();
        let (text, span) = self.model.recognize(samples)?;
        let text = text.trim();
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let (start, end) = span.unwrap_or((0, (samples.len() / MS) as u64));
        Ok(vec![Recognized {
            text: text.to_string(),
            start: StreamMs(start),
            end: StreamMs(end),
            lang: Lang::parse(LANG).ok(),
        }])
    }
}

/// For `EngineRegistry::asr("speech-streaming", check_options, factory)`.
pub fn factory(req: &kikimimic_core::engine::LoadRequest<'_>) -> Result<Box<dyn AsrEngine>> {
    let (asr, vad) = super::model_paths(req)?;
    Ok(Box::new(
        StreamingHaas::load(asr, vad).context("load streaming Haas")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_still_going_or_just_paused_is_not_cut() {
        assert_eq!(cut(&[(0, 16_000)], 16_000), Cut::None);
        assert_eq!(
            cut(&[(0, 16_000)], 16_000 + TRAILING_SILENCE - 1),
            Cut::None
        );
    }

    #[test]
    fn a_long_enough_pause_ends_the_utterance_at_the_last_speech() {
        let len = 40_000 + TRAILING_SILENCE;
        assert_eq!(
            cut(&[(3_000, 20_000), (25_000, 40_000)], len),
            Cut::Utterance {
                start: 3_000,
                end: 40_000
            }
        );
    }

    #[test]
    fn speech_without_a_pause_is_cut_at_the_limit() {
        assert_eq!(
            cut(&[(100, MAX_UTTERANCE)], MAX_UTTERANCE),
            Cut::Utterance {
                start: 100,
                end: MAX_UTTERANCE
            }
        );
    }

    #[test]
    fn silence_is_dropped_once_there_is_enough_of_it() {
        assert_eq!(cut(&[], SILENCE_DROP - 1), Cut::None);
        assert_eq!(cut(&[], SILENCE_DROP), Cut::Silence);
    }
}
