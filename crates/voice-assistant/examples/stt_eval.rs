//! Times the engine's Whisper on recorded utterances, set up as the engine sets it up (English,
//! context prompt), and prints `<file>\t<ms>\t<text>` per utterance.
//! `RAYON_NUM_THREADS=4 cargo run --release -p voice-assistant --example stt_eval -- target/utterances/utterance-*.wav`
//! WHISPER_SIZE picks the model (default base); WINDOW=short uses the short window instead of the full one;
//! GPU=1 runs on Metal (build with `--features metal`). PARAKEET=<model> times Parakeet instead
//! (`parakeet-110m`, the engine's, or `csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8`), on THREADS threads.
//! HEAR_AGAIN=1 times the Norwegian groceries' Whisper (sherpa-onnx, int8) told the speech is English,
//! the second listener for requests the first one got wrong.

use std::time::Instant;

use anyhow::Result;
use voice_assistant::lang::Lang;
use voice_assistant::whisper::{Transcribe, Transcriber, WakePrompt, Window};

mod common;

fn main() -> Result<()> {
    let paths: Vec<String> = std::env::args().skip(1).collect();
    if std::env::var_os("HEAR_AGAIN").is_some() {
        let files = voice_assistant::norwegian::NorwegianFiles::fetch(voice_assistant::norwegian::DEFAULT_REPO)?;
        let threads = std::env::var("THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(4);
        let whisper = voice_assistant::norwegian::Norwegian::load(&files, threads)?;
        whisper.transcribe_in(&[0i16; 24_000], "en");
        for path in &paths {
            let pcm = voice_rt::wav::read_mono(path, 24_000)?;
            let start = Instant::now();
            let text = whisper.transcribe_in(&pcm, "en");
            let name = path.rsplit('/').next().unwrap_or(path);
            println!("{name}\t{}\t{}", start.elapsed().as_millis(), text.replace(['\t', '\n'], " "));
        }
        return Ok(());
    }
    let mut t: Box<dyn Transcribe> = if std::env::var_os("PARAKEET").is_some() {
        Box::new(common::parakeet_from_env()?)
    } else {
        let window = (std::env::var("WINDOW").as_deref() == Ok("short")).then_some(Window::DEFAULT);
        let files = common::whisper_from_env()?;
        let mut t = Transcriber::load(&files, None, voice_assistant::stt::device(std::env::var_os("GPU").is_some())?)?
            .with_wake_prompt(WakePrompt::Context, "Jarvis")
            .with_window(window);
        t.restrict(Lang::English);
        Box::new(t)
    };
    // The first call sets up buffers; it is not what a request costs.
    t.transcribe(&[0i16; 24_000])?;
    for path in &paths {
        let pcm = voice_rt::wav::read_mono(path, 24_000)?;
        let start = Instant::now();
        let text = t.transcribe(&pcm)?.first().map(|c| c.text.clone()).unwrap_or_default();
        let name = path.rsplit('/').next().unwrap_or(path);
        println!("{name}\t{}\t{}", start.elapsed().as_millis(), text.replace(['\t', '\n'], " "));
    }
    Ok(())
}
