//! Norwegian words in an English assistant: OpenAI Whisper (int8, through sherpa-onnx) told the
//! language is Norwegian, for what the English listener cannot spell, such as shopping list items
//! said by their Norwegian names ("brunost", "rømme"). The same model told the language is English
//! hears an unclear request again (`hear-again`). Called only for those, so its cost is paid only
//! then.

use std::path::PathBuf;

use anyhow::{Context, Result};
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig, OfflineWhisperModelConfig};

use crate::models::HubRepo;
use crate::resample::resample_24k_to_16k;

/// sherpa-onnx's export of whisper-small: the smallest that writes Norwegian groceries well
/// (docs/benchmarks.md).
pub const DEFAULT_REPO: &str = "csukuangfj/sherpa-onnx-whisper-small";

/// The smallest export: the wake word's second name check (`wake-check-again`), where it names
/// nearly as many wake words as small, 7 times faster (docs/benchmarks.md). Its default limit of 6
/// tokens a second stays: the name comes first, and a higher one let it loop on noise for 1 s.
pub const WAKE_REPO: &str = "csukuangfj/sherpa-onnx-whisper-tiny.en";

pub struct NorwegianFiles {
    encoder: PathBuf,
    decoder: PathBuf,
    tokens: PathBuf,
}

impl NorwegianFiles {
    /// `repo` is `csukuangfj/sherpa-onnx-whisper-<size>`; its files are named after the size.
    pub fn fetch(repo: &str) -> Result<Self> {
        let size = repo.rsplit('-').next().unwrap_or("small");
        let repo = HubRepo::model(repo)?;
        let get = |file: String| repo.get(&file);
        Ok(Self {
            encoder: get(format!("{size}-encoder.int8.onnx"))?,
            decoder: get(format!("{size}-decoder.int8.onnx"))?,
            tokens: get(format!("{size}-tokens.txt"))?,
        })
    }

    pub fn encoder(&self) -> &PathBuf {
        &self.encoder
    }
}

pub struct Norwegian {
    recognizer: OfflineRecognizer,
}

/// Speech heard in a language given per call: Whisper here, a fake in the engine's tests.
pub trait HearIn: Send {
    /// The text of 24 kHz speech in `language` ("en", "no"); empty without words.
    fn hear_in(&self, pcm: &[i16], language: &str) -> String;
}

impl HearIn for Norwegian {
    fn hear_in(&self, pcm: &[i16], language: &str) -> String {
        self.transcribe_in(pcm, language)
    }
}

impl Norwegian {
    pub fn load(files: &NorwegianFiles, threads: usize) -> Result<Self> {
        let path = |p: &PathBuf| Some(p.to_string_lossy().into_owned());
        let mut config = OfflineRecognizerConfig::default();
        config.model_config.whisper = OfflineWhisperModelConfig {
            encoder: path(&files.encoder),
            decoder: path(&files.decoder),
            language: Some("no".into()),
            task: Some("transcribe".into()),
            ..Default::default()
        };
        config.model_config.tokens = path(&files.tokens);
        config.model_config.num_threads = threads.max(1) as i32;
        let recognizer = OfflineRecognizer::create(&config).context("loading Whisper for Norwegian")?;
        Ok(Self { recognizer })
    }

    /// The Norwegian text of 24 kHz speech; empty without words.
    pub fn transcribe(&self, pcm: &[i16]) -> String {
        self.transcribe_in(pcm, "no")
    }

    /// The text of 24 kHz speech in `language` ("en", "no"); empty without words. One loaded model
    /// serves both: the language is an option of each stream.
    pub fn transcribe_in(&self, pcm: &[i16], language: &str) -> String {
        let stream = self.recognizer.create_stream();
        stream.set_option("language", language);
        stream.accept_waveform(16_000, &resample_24k_to_16k(pcm));
        self.recognizer.decode(&stream);
        stream.get_result().map(|r| r.text.trim().to_owned()).unwrap_or_default()
    }
}
