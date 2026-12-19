//! Haas-ja v1.5 streaming on the real model and a real recording, fed as the
//! app feeds a lane. Opt-in, like `real_model.rs`:
//!
//! ```sh
//! KKM_SPEECH_DYLIB=/path/to/libspeech.4.dylib \
//!   KKM_HAAS_MODEL=/path/to/Haas-629M-ja-v1.5-Q8_0.gguf \
//!   KKM_SILERO=/path/to/ggml-silero-v5.1.2.bin KKM_STREAM_AUDIO=/path/to/16k-mono.wav \
//!   cargo test -p kikimimic-asr-speech --test real_streaming -- --ignored --nocapture
//! ```

use std::time::{Duration, Instant};

use kikimimic_core::domain::{LaneId, Lang, Pcm16k, Spoken};
use kikimimic_core::engine::AsrEngine;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
}

#[test]
#[ignore = "needs libspeech 0.20, Haas-ja v1.5 and a recording"]
fn a_recording_streams_into_utterances_whose_text_was_committed_live() {
    let mut engine = kikimimic_asr_speech::StreamingHaas::load(
        env("KKM_HAAS_MODEL").as_ref(),
        &env("KKM_SILERO"),
    )
    .unwrap();
    let mut reader = hound::WavReader::open(env("KKM_STREAM_AUDIO")).unwrap();
    assert_eq!(reader.spec().sample_rate, 16_000);
    assert_eq!(reader.spec().channels, 1);
    let samples: Vec<f32> = reader
        .samples::<i16>()
        .map(|s| s.unwrap() as f32 / i16::MAX as f32)
        .collect();
    let langs = Spoken::One(Lang::parse("ja").unwrap());
    let lane = LaneId(0);
    engine.open_lane(lane);

    let piece = 16 * engine.cadence().as_millis() as usize;
    let (mut committed, mut utterances) = (String::new(), Vec::new());
    let (mut busy, mut slowest) = (Duration::ZERO, Duration::ZERO);
    let started = Instant::now();
    for (i, chunk) in samples.chunks(piece).enumerate() {
        engine.push(lane, &Pcm16k::assume_16k(chunk.to_vec()));
        let t = Instant::now();
        let step = engine.step(lane, &langs).unwrap();
        let took = t.elapsed();
        busy += took;
        slowest = slowest.max(took);
        let Some(step) = step else { continue };
        committed.push_str(&step.committed_delta);
        if let Some(u) = step.utterance {
            let heard_at = (i + 1) * piece / 16;
            println!(
                "[{:>6}-{:>6} ms, out at {heard_at:>6} ms] {}",
                u.start.0, u.end.0, u.text
            );
            utterances.push(u);
        }
    }
    for step in engine.finish(lane, &langs).unwrap() {
        committed.push_str(&step.committed_delta);
        utterances.extend(step.utterance);
    }
    let audio = Duration::from_secs_f64(samples.len() as f64 / 16_000.0);
    println!(
        "{} utterances; audio {audio:.1?}, wall {:.1?}, steps busy {busy:.1?} (slowest {slowest:.0?})",
        utterances.len(),
        started.elapsed()
    );

    assert!(!utterances.is_empty(), "nothing was recognized");
    let joined: String = utterances.iter().map(|u| u.text.as_str()).collect();
    assert_eq!(
        committed.split_whitespace().collect::<String>(),
        joined.split_whitespace().collect::<String>(),
        "every utterance's text was committed live, nothing more"
    );
    assert!(
        utterances.windows(2).all(|w| w[0].end <= w[1].start),
        "utterances follow one another"
    );
    assert!(busy < audio, "keeps up with real time");
}
