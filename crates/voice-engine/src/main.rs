use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};
use tracing::{info, warn};
use voice_assistant::dialog::WakeWord;
use voice_assistant::ha::HomeAssistant;
use voice_assistant::lang::Lang;
use voice_assistant::parakeet::{Parakeet, ParakeetFiles};
use voice_assistant::speech_cache::CachedTts;
use voice_assistant::tts::Tts;
use voice_assistant::whisper::{Transcribe, Transcriber, WakePrompt, WhisperFiles, Window};
use voice_assistant::wyoming::WyomingTts;
use voice_codec::MimiCodec;
use voice_engine::assistant::{AssistantConfig, AssistantHandle, AssistantProcessor};
use voice_engine::settings;
use voice_engine::{
    metrics::{serve_http, SpeechClips},
    satellite::{AnswerPlayer, SatelliteConfig, ServerWake},
    serve,
    web::Web,
    Config, FrameProcessor, LoopbackEngine, Metrics, MimiProcessor, Passthrough, UdpTransport,
};

// Debug builds abort on any allocation inside a `no_alloc` section. Release builds use mimalloc
// for its tail latency; the guards compile to nothing there.
#[cfg(debug_assertions)]
#[global_allocator]
static ALLOC: voice_rt::noalloc::AllocDisabler = voice_rt::noalloc::AllocDisabler;

#[cfg(not(debug_assertions))]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// The sentences spoken most that are rendered first after a start.
const OFTEN_SPOKEN: usize = 500;

#[derive(Clone, Copy, ValueEnum)]
enum Processor {
    /// Mimi encode -> loopback engine -> Mimi decode.
    Mimi,
    /// Echo PCM without touching a model.
    Passthrough,
    /// Voice assistant (wake word, default "Homie"): speech to text, skills, a spoken reply.
    Assistant,
}

#[derive(Clone, Copy, ValueEnum)]
enum WakePromptArg {
    None,
    Name,
    Context,
}

#[derive(Clone, Copy, ValueEnum)]
enum EnglishTts {
    /// macOS `say`.
    Say,
    /// Piper over Wyoming (`--piper`).
    Piper,
    /// Kokoro through Kokoro-FastAPI (`--kokoro-url`).
    Kokoro,
    /// Kokoro in the engine (sherpa-onnx): no server, about a quarter faster on the same CPUs.
    KokoroOnnx,
    /// Phonon 31M in the engine: streamed, first sound in about 50 ms on the cluster's CPU.
    Phonon,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum NorwegianTts {
    /// macOS `say` (`--say-voice-no`).
    Say,
    /// Piper over Wyoming (`--piper`).
    Piper,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ListenerKind {
    /// NB-Whisper per utterance: English and Norwegian.
    Whisper,
    /// NVIDIA Parakeet TDT per utterance (int8, sherpa-onnx): English only. Much faster than
    /// whisper-base on a CPU and more accurate on the Voice PE's recordings.
    Parakeet,
}

#[derive(Parser)]
#[command(about = "Low-latency UDP voice engine")]
struct Args {
    /// Settings file (YAML, e.g. a mounted ConfigMap): `option-name: value` for any option below.
    /// Command line and environment win over it; `X_FILE` reads the variable `X` from a file.
    #[arg(long, env = settings::CONFIG_ENV)]
    config: Option<PathBuf>,
    #[arg(long, env = "VOICE_BIND", default_value = "0.0.0.0:7000")]
    bind: SocketAddr,
    #[arg(long, env = "VOICE_METRICS_BIND", default_value = "0.0.0.0:9090")]
    metrics_bind: SocketAddr,
    #[arg(long, env = "VOICE_PROCESSOR", value_enum, default_value = "mimi")]
    processor: Processor,
    /// Candle-format Mimi safetensors. Downloaded from Hugging Face when omitted.
    #[arg(long, env = "VOICE_MIMI_MODEL")]
    mimi_model: Option<PathBuf>,
    /// Compute threads for candle. Set this to the pod's CPU count: the default is the host's
    /// core count, which oversubscribes a pod with a smaller cpuset.
    #[arg(long, env = "VOICE_THREADS")]
    threads: Option<usize>,
    /// Core to pin the model thread to.
    #[arg(long, env = "VOICE_MODEL_CORE")]
    model_core: Option<usize>,
    /// Reordering tolerance in 20 ms packets.
    #[arg(long, env = "VOICE_JITTER_DEPTH", default_value_t = 2)]
    jitter_depth: u32,
    #[arg(long, env = "VOICE_SESSION_TIMEOUT_SECS", default_value_t = 5)]
    session_timeout_secs: u64,
    /// How the assistant listens.
    #[arg(long, env = "VOICE_LISTENER", value_enum, default_value = "whisper")]
    listener: ListenerKind,
    /// Also understand and answer Norwegian. Off: English only, and the language-ID model
    /// (openai/whisper-tiny) is not loaded.
    #[arg(long, env = "VOICE_NORWEGIAN", default_value_t = false, action = clap::ArgAction::Set)]
    norwegian: bool,
    /// The assistant's name: saying it wakes the assistant.
    #[arg(long, env = "VOICE_WAKE_NAME", default_value = "Homie")]
    wake_name: String,
    /// Serve a page on the metrics port with everything the assistant understands, and a box that
    /// shows how a phrase is understood (nothing is acted on).
    #[arg(long, env = "VOICE_WEB", default_value_t = false, action = clap::ArgAction::Set)]
    web: bool,
    /// Keep rendered English speech here (one folder per voice): fixed sentences are rendered ahead
    /// of time and played back at once, jokes come from the built-in list, and slow answers open
    /// with a lead-in while the sentence with live data is synthesized.
    #[arg(long, env = "VOICE_SPEECH_CACHE")]
    speech_cache: Option<PathBuf>,
    /// Speak English answers like a butler and address the user this way, e.g. "sir".
    #[arg(long, env = "VOICE_HONORIFIC")]
    honorific: Option<String>,
    /// Address female voices this way, e.g. "ma'am", and male ones by `--honorific`. Each wake word
    /// is classified by how the voice sounds (a 30 MB model, downloaded on first use); a voice it
    /// is not sure of gets no honorific.
    #[arg(long, env = "VOICE_HONORIFIC_FEMALE")]
    honorific_female: Option<String>,
    /// Other ways the transcriber writes the name, comma-separated (see DUMP / `--dump-utterances`).
    #[arg(long, env = "VOICE_WAKE_SPELLINGS", value_delimiter = ',')]
    wake_spellings: Vec<String>,
    /// How Whisper is taught the name's spelling. Default: `context` for OpenAI checkpoints,
    /// `name` for NB-Whisper.
    #[arg(long, env = "VOICE_WAKE_PROMPT", value_enum)]
    wake_prompt: Option<WakePromptArg>,
    /// Write every detected utterance here as a wav, for tuning recognition on real voices.
    #[arg(long, env = "VOICE_DUMP_UTTERANCES")]
    dump_utterances: Option<PathBuf>,
    /// Delete recordings in `dump-utterances` made more than this many days before the newest one
    /// (checked every hour), so a quiet week keeps the last days of use. Default: keep them all.
    #[arg(long, env = "VOICE_DUMP_KEEP_DAYS", value_parser = clap::value_parser!(u32).range(1..))]
    dump_keep_days: Option<u32>,
    /// Log requests no skill handled here, one JSON object per line, to see what to build next.
    /// The web page lists the latest. Corrections learned from repeats are kept next to it, in
    /// `learned.json`.
    #[arg(long, env = "VOICE_UNHANDLED_LOG")]
    unhandled_log: Option<PathBuf>,
    /// Keep timers, reminders and wake-up alarms in this JSON file, so they survive a restart.
    /// Default: `timers.json` next to `unhandled-log`; without either they live in memory only.
    #[arg(long, env = "VOICE_TIMERS_FILE")]
    timers_file: Option<PathBuf>,
    /// Keep the notes ("remember that ...") in this JSON file, so they survive a restart.
    /// Default: `memory.json` next to `unhandled-log`; without either they live in memory only.
    #[arg(long, env = "VOICE_MEMORY_FILE")]
    memory_file: Option<PathBuf>,
    /// Whisper size: base (290 MB) or small (970 MB, more accurate).
    #[arg(long, env = "VOICE_WHISPER_SIZE", default_value = "base")]
    whisper_size: String,
    /// Encode Whisper's full 30 s window, the way it was trained, instead of the utterance and a
    /// few seconds of silence. The short window is about three times faster on a short request, but
    /// on real satellite recordings it loops ("What are you doing?" ten times) or invents words.
    #[arg(long, env = "VOICE_WHISPER_FULL_WINDOW", default_value_t = true, action = clap::ArgAction::Set)]
    whisper_full_window: bool,
    /// Hugging Face repo of the Whisper model, overriding the size-based default (openai/whisper-*,
    /// or NbAiLab/nb-whisper-* with Norwegian on).
    #[arg(long, env = "VOICE_WHISPER_REPO")]
    whisper_repo: Option<String>,
    /// Parakeet model: `parakeet-110m` (fast, from the sherpa-onnx release), a local directory, or a
    /// Hugging Face repo with the sherpa-onnx export, such as the slower and more accurate
    /// csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8.
    #[arg(long, env = "VOICE_PARAKEET_REPO", default_value = voice_assistant::parakeet::DEFAULT_REPO)]
    parakeet_repo: String,
    /// Parakeet model for the name check on a wake word, in the same forms; empty uses the listener's
    /// model. The 110M misses the name in about one wake word in seven that the 0.6B v2 hears, and the
    /// check runs while the request is still being spoken, so the slower model costs nothing there.
    #[arg(long, env = "VOICE_PARAKEET_WAKE_REPO", default_value = voice_assistant::parakeet::LARGE_REPO)]
    parakeet_wake_repo: String,
    /// Compute threads for that name check's model, at most `threads`. The music waits for the check
    /// after a wake, so 4 keeps it near its time at 6 threads (2 would take about 0.6 s on the
    /// cluster), and on 6 cores 2 stay free for the request's draft, transcribed meanwhile.
    #[arg(long, env = "VOICE_WAKE_CHECK_THREADS", default_value_t = 4)]
    wake_check_threads: usize,
    /// A wake word whose name check heard no name is heard again by a small Whisper in English: the
    /// two name different wake words ("Page orders." is "Hey, Jarvis." to it). Only for wake words
    /// without the name: about 0.05 s a check on an M4 Pro, about 0.4 s on the cluster's CPU, where
    /// it runs on the worker's thread (startup logs the time of one).
    #[arg(long, env = "VOICE_WAKE_CHECK_AGAIN", default_value_t = false, action = clap::ArgAction::Set)]
    wake_check_again: bool,
    /// The Whisper for that second check (sherpa-onnx export, int8).
    #[arg(long, env = "VOICE_WAKE_CHECK_AGAIN_MODEL", default_value = voice_assistant::norwegian::WAKE_REPO)]
    wake_check_again_model: String,
    /// Run Whisper on the Apple GPU. Needs a build with `--features metal`.
    #[arg(long, env = "VOICE_STT_GPU")]
    stt_gpu: bool,
    /// Home Assistant base URL, for example http://homeassistant.local:8123. Lights need this and a token.
    #[arg(long, env = "HA_URL")]
    ha_url: Option<String>,
    /// The TV's Home Assistant media player, e.g. media_player.living_room_tv. Default: the media
    /// player that is a TV by its device class or name.
    #[arg(long, env = "VOICE_TV")]
    tv: Option<String>,
    /// The Plex server, for "play <title> on Plex", e.g. http://plex.example.lan:32400. Home
    /// Assistant needs its Plex integration for the same server, which lets the TV's Cast player
    /// play from it.
    #[arg(long, env = "VOICE_PLEX_URL")]
    plex_url: Option<String>,
    /// A Plex token for that server (`PlexOnlineToken` in the server's Preferences.xml).
    #[arg(long, env = "VOICE_PLEX_TOKEN", hide_env_values = true)]
    plex_token: Option<String>,
    /// The engine's `/tv` page as the TV reaches it, e.g. https://voice.example.lan/tv. "Show the
    /// weather on the TV" opens it in the TV's browser (LG webOS integration). Unset: only a page
    /// already open shows it.
    #[arg(long, env = "VOICE_SCREEN_URL")]
    screen_url: Option<String>,
    /// Speak at once when a smoke, carbon monoxide, gas, water or breaking glass sensor in Home
    /// Assistant goes off, and every five minutes while it stays on.
    #[arg(long, env = "VOICE_ALERTS", default_value_t = true, action = clap::ArgAction::Set)]
    alerts: bool,
    /// Brightness in percent the bedroom lights that are on dim to at bedtime ("good night"), warm white.
    #[arg(long, env = "VOICE_BEDTIME_LIGHT", default_value_t = 20, value_parser = clap::value_parser!(u8).range(1..=100))]
    bedtime_light: u8,
    /// Lights or switches whose off is a power cycle, comma-separated: whatever turns them off (a
    /// request, a routine, the lockdown, the hub) turns them off and, a few seconds later, on again.
    /// A smart plug in front of lights with their own sensor: the cut turns them off, the power back
    /// lets the sensor switch them on next time.
    #[arg(long, env = "VOICE_POWER_CYCLE", value_delimiter = ',')]
    power_cycle: Vec<String>,
    /// The room whose lights come on when you come home ("I'm home"), whatever the time. Unset:
    /// the microphone's room, after dark only.
    #[arg(long, env = "VOICE_HOME_ROOM")]
    home_room: Option<String>,
    /// Music that starts when you come home: "liked" for Liked Songs, or a playlist's name. Unset: none.
    #[arg(long, env = "VOICE_HOME_MUSIC")]
    home_music: Option<String>,
    /// What "initiate lockdown" plays, as a song search.
    #[arg(long, env = "VOICE_LOCKDOWN_MUSIC", default_value = "Mombasa by Hans Zimmer")]
    lockdown_music: String,
    /// The music's volume during a lockdown, in percent (music already louder stays as loud); standing
    /// down puts the old one back.
    #[arg(long, env = "VOICE_LOCKDOWN_VOLUME", default_value_t = 85, value_parser = clap::value_parser!(u8).range(1..=100))]
    lockdown_volume: u8,
    /// What "what do you think about open source?" plays with party mode, as a song search.
    #[arg(long, env = "VOICE_OPEN_SOURCE_MUSIC", default_value = "Freed from Desire by Gala")]
    open_source_music: String,
    /// Shopping list items under their Norwegian names: an English or misheard item is matched to a
    /// Norwegian grocery, and an item said by itself after "add" is heard again by Whisper in Norwegian.
    #[arg(long, env = "VOICE_NORWEGIAN_GROCERIES", default_value_t = false, action = clap::ArgAction::Set)]
    norwegian_groceries: bool,
    /// The Whisper model for those items and for `hear-again` (sherpa-onnx export, int8).
    #[arg(long, env = "VOICE_NORWEGIAN_GROCERIES_MODEL", default_value = voice_assistant::norwegian::DEFAULT_REPO)]
    norwegian_groceries_model: String,
    /// A short request said to the assistant that the rules do not know is heard again by that
    /// Whisper in English: its words are acted on when they are a known request, and "Sorry, I
    /// didn't get that." answers words the two listeners hear differently, instead of the chat model.
    #[arg(long, env = "VOICE_HEAR_AGAIN", default_value_t = false, action = clap::ArgAction::Set)]
    hear_again: bool,
    /// The Hue bridge's address, for party mode (the lights following the music).
    #[arg(long, env = "VOICE_HUE_BRIDGE")]
    hue_bridge: Option<String>,
    /// The bridge's key for innestemme: POST {"devicetype": "innestemme#engine", "generateclientkey":
    /// true} to https://<bridge>/api after pressing its link button; this is `username`.
    #[arg(long, env = "VOICE_HUE_APP_KEY")]
    hue_app_key: Option<String>,
    /// The `clientkey` from the same answer, for the bridge's entertainment stream.
    #[arg(long, env = "VOICE_HUE_CLIENT_KEY")]
    hue_client_key: Option<String>,
    /// Full-size face images for the hub page (`idle.jpg`, `listening.jpg`, `speaking.jpg`); the
    /// built-in raccoon otherwise.
    #[arg(long, env = "VOICE_HUB_FACES")]
    hub_faces: Option<PathBuf>,
    /// Home Assistant long-lived access token (Profile > Security in the HA UI).
    #[arg(long, env = "HA_TOKEN", hide_env_values = true)]
    ha_token: Option<String>,
    /// Place for weather questions that name none.
    #[arg(long, env = "VOICE_HOME")]
    home: Option<String>,
    /// The home's street address ("Karl Johans gate 22, Oslo") or coordinates ("59.9132, 10.7403"):
    /// weather for exactly there, and departures from the stops nearest it.
    #[arg(long, env = "VOICE_ADDRESS")]
    address: Option<String>,
    /// Stops for "when's the next bus", comma-separated names or Entur ids (NSR:StopPlace:58404).
    /// Default: the stops nearest `address`.
    #[arg(long, env = "VOICE_TRANSIT_STOPS", value_delimiter = ',')]
    transit_stops: Vec<String>,
    /// Norwegian electricity price area (NO1-NO5) for "what does power cost". Default: a guess from
    /// `address`.
    #[arg(long, env = "VOICE_PRICE_AREA")]
    price_area: Option<String>,
    /// Your email or website, sent in the User-Agent to MET Norway (Yr), which asks for a contact.
    #[arg(long, env = "VOICE_CONTACT")]
    contact: Option<String>,
    /// RSS feeds for English headlines ("what's the news?", the morning briefing), comma-separated,
    /// each `Name=URL` (the name introduces its headlines) or a URL. Default: BBC News and Norway
    /// (newsinenglish.no).
    #[arg(long, env = "VOICE_NEWS_FEEDS", value_delimiter = ',', default_values = voice_assistant::news::ENGLISH_FEEDS)]
    news_feeds: Vec<String>,
    /// RSS feeds for Norwegian headlines, the same way. Default: NRK.
    #[arg(long, env = "VOICE_NEWS_FEEDS_NO", value_delimiter = ',', default_values = voice_assistant::news::NORWEGIAN_FEEDS)]
    news_feeds_no: Vec<String>,
    /// Speech engine for English replies. `say` needs nothing running; Kokoro sounds natural but
    /// needs its server (`make kokoro`), and the engine does not start without it.
    #[arg(long, env = "VOICE_ENGLISH_TTS", value_enum, default_value = "say")]
    english_tts: EnglishTts,
    /// macOS `say` voice for English replies with `--english-tts say`; the system default when omitted.
    #[arg(long, env = "VOICE_SAY_VOICE")]
    say_voice: Option<String>,
    /// Speech engine for Norwegian replies. Default: Piper when `--piper` is set, else macOS `say`.
    #[arg(long, env = "VOICE_NORWEGIAN_TTS", value_enum)]
    norwegian_tts: Option<NorwegianTts>,
    /// Wyoming Piper server, host:port: Home Assistant's Piper add-on (with its port exposed), a
    /// sidecar container, or a local `rhasspy/wyoming-piper`.
    #[arg(long, env = "VOICE_PIPER")]
    piper: Option<String>,
    /// Piper voice for Norwegian replies.
    #[arg(long, env = "VOICE_PIPER_VOICE_NO", default_value = "no_NO-talesyntese-medium")]
    piper_voice_no: String,
    /// Piper voice for English replies with `--english-tts piper`; the server's default when omitted.
    #[arg(long, env = "VOICE_PIPER_VOICE_EN")]
    piper_voice_en: Option<String>,
    /// Kokoro-FastAPI server for `--english-tts kokoro`, e.g. http://127.0.0.1:8880.
    #[arg(long, env = "VOICE_KOKORO_URL", default_value = "http://127.0.0.1:8880")]
    kokoro_url: String,
    /// Kokoro voice, e.g. am_onyx (American, deep) or bm_george (British).
    #[arg(long, env = "VOICE_KOKORO_VOICE", default_value = "am_onyx")]
    kokoro_voice: String,
    /// Phonon voice from Gradium's catalogue, e.g. Hugh (British, soft) or Toby.
    #[arg(long, env = "VOICE_PHONON_VOICE", default_value = "Hugh")]
    phonon_voice: String,
    /// How much Phonon's takes vary: 0 is the same take every time and clean after numbers.
    #[arg(long, env = "VOICE_PHONON_TEMPERATURE", default_value_t = 0.0)]
    phonon_temperature: f32,
    /// Phonon's full-precision weights instead of int8 (slower on the cluster's CPU).
    #[arg(long, env = "VOICE_PHONON_F32")]
    phonon_f32: bool,
    /// macOS `say` voice for Norwegian replies.
    #[arg(long, env = "VOICE_SAY_VOICE_NO", default_value = "Nora")]
    say_voice_no: String,
    /// Music Assistant player that music plays on: its name or its media_player entity id.
    /// Optional when Music Assistant has exactly one player.
    #[arg(long, env = "VOICE_SPEAKER")]
    speaker: Option<String>,
    /// The room the microphone is in ("Living Room"), for "turn off the lights" without a room.
    /// Default for a satellite: its area in Home Assistant.
    #[arg(long, env = "VOICE_ROOM")]
    room: Option<String>,
    /// OpenAI-compatible API for requests the rules do not recognise, e.g.
    /// http://127.0.0.1:11434/v1 (Ollama). Off when unset.
    #[arg(long, env = "VOICE_LLM_URL")]
    llm_url: Option<String>,
    /// Model name at `--llm-url`. Qwen3 4B instruct measured best on CPU (see docs/benchmarks.md).
    #[arg(long, env = "VOICE_LLM_MODEL", default_value = "qwen3:4b-instruct")]
    llm_model: String,
    /// API key for `--llm-url`, when it needs one.
    #[arg(long, env = "VOICE_LLM_KEY", hide_env_values = true)]
    llm_key: Option<String>,
    /// Give up on the language model after this long and answer from the rules.
    #[arg(long, env = "VOICE_LLM_TIMEOUT_SECS", default_value_t = 15)]
    llm_timeout_secs: u64,
    /// Ollama server for open talk the rules do not recognise ("How are you feeling?"), e.g.
    /// http://127.0.0.1:11434. Spoken a sentence at a time. Not used when `--llm-url` is set. Off
    /// when unset.
    #[arg(long, env = "VOICE_CHAT_URL")]
    chat_url: Option<String>,
    /// Model at `--chat-url`. Gemma 4 E2B gave the first sentence in 1.2-1.8 s on the cluster's
    /// CPUs (see docs/benchmarks.md).
    #[arg(long, env = "VOICE_CHAT_MODEL", default_value = "gemma4:e2b")]
    chat_model: String,
    /// The chat model's threads: the CPU limit of its server. More than the limit is throttled.
    #[arg(long, env = "VOICE_CHAT_THREADS", default_value_t = 4)]
    chat_threads: u32,
    /// Give up on a chat answer after this long, its speech included; what was said by then stays.
    #[arg(long, env = "VOICE_CHAT_TIMEOUT_SECS", default_value_t = 60)]
    chat_timeout_secs: u64,
    /// ESPHome voice satellite to be the voice assistant for, host:port (a Voice PE: its IP and
    /// 6053). Disable the device's Assist satellite entity in Home Assistant first: a device
    /// streams to one voice assistant only.
    #[arg(long, env = "VOICE_SATELLITE")]
    satellite: Option<String>,
    /// The satellite's API encryption key (base64), when it has one.
    #[arg(long, env = "VOICE_SATELLITE_KEY", hide_env_values = true)]
    satellite_key: Option<String>,
    /// Base URL a satellite fetches spoken answers from, e.g. http://voice.lan:9090. Default: this
    /// host's address toward the device and the metrics port.
    #[arg(long, env = "VOICE_PUBLIC_URL")]
    public_url: Option<String>,
    /// Start playing a spoken answer on a satellite that fetches a URL while it is still being
    /// synthesized, like Home Assistant does; `false` serves each answer once it is complete.
    #[arg(long, env = "VOICE_SATELLITE_STREAM", default_value_t = true, action = clap::ArgAction::Set)]
    satellite_stream: bool,
    /// Home Assistant media player that speaks a satellite's answers instead of the device, e.g.
    /// media_player.living_room (a Sonos), as an announcement over whatever it plays.
    #[arg(long, env = "VOICE_ANSWER_PLAYER")]
    answer_player: Option<String>,
    /// The satellite's own wake words to turn on, comma-separated phrases or ids, e.g. "Okay
    /// Nabu,Hey Jarvis". Only words in the device's firmware (Voice PE: Okay Nabu, Hey Jarvis, Hey
    /// Mycroft).
    /// Home Assistant's wake word selects do not reach the device while the engine holds it.
    #[arg(long, env = "VOICE_SATELLITE_WAKE_WORDS", value_delimiter = ',')]
    satellite_wake_words: Vec<String>,
    /// Detect the wake word in the engine instead of on the satellite: an openWakeWord model by
    /// name (hey_jarvis) or the path to a `.onnx` model of your own. The satellite must stream
    /// continuously (its wake word processing "in Home Assistant").
    #[arg(long, env = "VOICE_WAKE_MODEL")]
    wake_model: Option<String>,
    /// Score from 0 to 1 at which `--wake-model` wakes. Lower wakes more easily, and falsely more
    /// often; misses above 0.2 are logged with their score.
    #[arg(long, env = "VOICE_WAKE_THRESHOLD", default_value_t = 0.5)]
    wake_threshold: f32,
    /// Scores from here up to `--wake-threshold` wake when the listener hears the name in them: a
    /// voice the model scores low still wakes it, and the TV, without the name, does not. Off when
    /// unset.
    #[arg(long, env = "VOICE_WAKE_CHECK_FROM")]
    wake_check_from: Option<f32>,
    /// Lets Home Assistant automations speak through the assistant: `POST /api/announce` on the web
    /// page's port (`--web`) with `Authorization: Bearer <this>`. Off when unset.
    #[arg(long, env = "VOICE_ANNOUNCE_TOKEN", hide_env_values = true)]
    announce_token: Option<String>,
    /// Lets a phone (a Siri shortcut) ask the assistant anything it is asked by voice:
    /// `POST /api/ask?q=...` on the web page's port (`--web`) with `Authorization: Bearer <this>`.
    /// The answer comes back as text. Off when unset.
    #[arg(long, env = "VOICE_ASK_TOKEN", hide_env_values = true)]
    ask_token: Option<String>,
    /// Serves the listener and the voice to Home Assistant over Wyoming (its `wyoming` integration)
    /// on this address, for example 0.0.0.0:10300. Off when unset. Needs `--processor assistant`.
    #[arg(long, env = "VOICE_WYOMING_BIND")]
    wyoming_bind: Option<SocketAddr>,
    /// Announcement volume on `--answer-player`, 0 to 1. Default: the player's own volume.
    #[arg(long, env = "VOICE_ANSWER_VOLUME")]
    answer_volume: Option<f32>,
    /// Download and load the models, then exit.
    #[arg(long)]
    download_only: bool,
    /// SO_BUSY_POLL in microseconds (Linux only).
    #[arg(long, env = "VOICE_BUSY_POLL_US")]
    busy_poll_us: Option<u32>,
}

impl Args {
    /// Home Assistant's URL and token, when both are set.
    fn home_assistant(&self) -> Option<(String, String)> {
        self.ha_url.clone().zip(self.ha_token.clone())
    }

    fn wake_word(&self) -> WakeWord {
        WakeWord::new(&self.wake_name).with_spellings(&self.wake_spellings)
    }

    fn timers_file(&self) -> Option<PathBuf> {
        self.timers_file.clone().or_else(|| self.unhandled_log.as_ref().map(|path| path.with_file_name("timers.json")))
    }

    fn memory_file(&self) -> Option<PathBuf> {
        self.memory_file.clone().or_else(|| self.unhandled_log.as_ref().map(|path| path.with_file_name("memory.json")))
    }
}

impl ListenerKind {
    /// The name the web page and the Wyoming server show.
    fn name(self) -> &'static str {
        match self {
            ListenerKind::Whisper => "whisper",
            ListenerKind::Parakeet => "parakeet",
        }
    }
}

impl EnglishTts {
    /// The English voice as people read it, and its speech cache folder: one folder per voice that
    /// sounds different.
    fn voice(self, args: &Args) -> (String, String) {
        let or_default = |voice: &Option<String>| voice.as_deref().unwrap_or("default").to_owned();
        let named = |voice: &Option<String>| voice.as_deref().map(|v| format!(", {v}")).unwrap_or_default();
        match self {
            EnglishTts::Say => {
                (format!("macOS say{}", named(&args.say_voice)), format!("say-{}", or_default(&args.say_voice)))
            }
            EnglishTts::Piper => {
                (format!("Piper{}", named(&args.piper_voice_en)), format!("piper-{}", or_default(&args.piper_voice_en)))
            }
            EnglishTts::Kokoro => (format!("Kokoro, {}", args.kokoro_voice), format!("kokoro-{}", args.kokoro_voice)),
            // Its own pronunciation (espeak-ng, not Kokoro-FastAPI's): not the same audio.
            EnglishTts::KokoroOnnx => {
                (format!("Kokoro, {}", args.kokoro_voice), format!("kokoro-onnx-{}", args.kokoro_voice))
            }
            // Weights and temperature change the audio, so each gets its own folder.
            EnglishTts::Phonon => (
                format!("Phonon, {}", args.phonon_voice),
                format!(
                    "phonon-{}-t{}{}",
                    args.phonon_voice.to_lowercase(),
                    args.phonon_temperature,
                    if args.phonon_f32 { "" } else { "-int8" }
                ),
            ),
        }
    }
}

/// What the assistant, the web page and the satellite share.
struct Shared {
    activity: Arc<voice_engine::activity::Activity>,
    unhandled: Option<Arc<voice_engine::unhandled::UnhandledLog>>,
    learned: Arc<voice_engine::learned::Learned>,
}

/// The assistant's speech: both languages, and a second English voice that renders fixed sentences
/// ahead of time when there is a speech cache.
struct Voices {
    tts: Box<dyn Tts>,
    renderer: Option<Box<dyn Tts>>,
    often_spoken: Vec<String>,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let args = args()?;
    voice_assistant::ha::set_power_cycle(args.power_cycle.clone());
    let threads = compute_threads(&args);
    let shared = Shared {
        activity: Arc::new(voice_engine::activity::Activity::default()),
        unhandled: args.unhandled_log.clone().map(|path| Arc::new(voice_engine::unhandled::UnhandledLog::new(path))),
        learned: Arc::new(voice_engine::learned::Learned::new(
            args.unhandled_log.as_ref().map(|path| path.with_file_name("learned.json")),
        )),
    };
    let (processor, handle) = processor(&args, threads, &shared)?;
    let server_wake = server_wake(&args)?;
    if args.download_only {
        info!("models downloaded and loaded");
        return Ok(());
    }
    // The network side is one task; a single-threaded runtime keeps it off the compute cores.
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(network(args, threads, processor, handle, server_wake, shared))
}

/// The settings in layers (file, environment, command line), each logged with where it came from.
fn args() -> Result<Args> {
    let raw: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let layered = settings::layered(&Args::command(), &raw, &|var| std::env::var(var).ok())?;
    let args = Args::from_arg_matches(&layered.apply(Args::command()).get_matches_from(raw))?;
    for (name, source) in layered.sources() {
        info!(name, source, "setting");
    }
    Ok(args)
}

/// Sets the compute thread count. Runs before anything starts a compute pool.
fn compute_threads(args: &Args) -> usize {
    let threads = args.threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    // Sets an environment variable: before the compute pool's threads exist.
    if matches!(args.english_tts, EnglishTts::Phonon) {
        voice_assistant::phonon::set_threads(threads);
    }
    voice_rt::threads::configure_compute_threads(threads);
    info!(
        threads,
        avx = candle::utils::with_avx(),
        neon = candle::utils::with_neon(),
        f16c = candle::utils::with_f16c(),
        "compute configured"
    );
    threads
}

/// What handles the audio, and the assistant's handle when it is the assistant.
fn processor(
    args: &Args,
    threads: usize,
    shared: &Shared,
) -> Result<(Box<dyn FrameProcessor>, Option<AssistantHandle>)> {
    Ok(match args.processor {
        Processor::Passthrough => (Box::new(Passthrough), None),
        Processor::Mimi => {
            let path = match args.mimi_model.clone() {
                Some(path) => path,
                None => MimiCodec::fetch_weights()?,
            };
            info!(path = %path.display(), "loading mimi");
            (Box::new(MimiProcessor::new(MimiCodec::load(&path)?, LoopbackEngine)), None)
        }
        Processor::Assistant => {
            let device = voice_assistant::stt::device(args.stt_gpu)?;
            let listener = listener(args, threads, device)?;
            let wake_listener = wake_listener(args, threads)?;
            let voices = voices(args, threads)?;
            let config = assistant_config(args, threads, wake_listener, voices.renderer, voices.often_spoken, shared)?;
            let assistant = AssistantProcessor::new(listener, voices.tts, config)?;
            let handle = assistant.handle();
            (Box::new(assistant), Some(handle))
        }
    })
}

/// The model that transcribes requests.
fn listener(args: &Args, threads: usize, device: candle::Device) -> Result<Box<dyn Transcribe>> {
    Ok(match args.listener {
        ListenerKind::Whisper => {
            let repo = args
                .whisper_repo
                .clone()
                .unwrap_or_else(|| voice_assistant::whisper::default_repo(args.norwegian, &args.whisper_size));
            let files = WhisperFiles::fetch(&repo)?;
            info!(model = %files.model.display(), ?device, "loading whisper");
            let language_id = match args.norwegian {
                true => Some(WhisperFiles::fetch(voice_assistant::whisper::LANGUAGE_ID_REPO)?),
                false => None,
            };
            let transcriber = Transcriber::load(&files, language_id.as_ref(), device)?;
            let prompt = match args.wake_prompt {
                Some(WakePromptArg::None) => WakePrompt::None,
                Some(WakePromptArg::Name) => WakePrompt::Name,
                Some(WakePromptArg::Context) => WakePrompt::Context,
                None if repo.starts_with("openai/") => WakePrompt::Context,
                None => WakePrompt::Name,
            };
            info!(?prompt, "wake word prompt");
            let window = (!args.whisper_full_window).then_some(Window::DEFAULT);
            let mut transcriber = transcriber.with_wake_prompt(prompt, &args.wake_name).with_window(window);
            info!(prompt = transcriber.prompt_text(), "whisper prompt");
            if !args.norwegian {
                transcriber.restrict(Lang::English);
            }
            Box::new(transcriber)
        }
        ListenerKind::Parakeet => {
            if args.norwegian {
                warn!("Parakeet understands English only; Norwegian requests will not be understood");
            }
            let files = ParakeetFiles::fetch(&args.parakeet_repo)?;
            info!(model = %files.encoder.display(), threads, "loading parakeet");
            Box::new(Parakeet::load(&files, threads)?)
        }
    })
}

/// A second Parakeet model for the name check on a wake word, when it is not the listener's.
fn wake_listener(args: &Args, threads: usize) -> Result<Option<Box<dyn Transcribe>>> {
    match args.listener {
        ListenerKind::Parakeet
            if !args.parakeet_wake_repo.is_empty() && args.parakeet_wake_repo != args.parakeet_repo =>
        {
            let files = ParakeetFiles::fetch(&args.parakeet_wake_repo)?;
            let threads = args.wake_check_threads.clamp(1, threads);
            info!(model = %files.encoder.display(), threads, "loading parakeet for the wake word check");
            Ok(Some(Box::new(Parakeet::load(&files, threads)?)))
        }
        _ => Ok(None),
    }
}

/// The second name check's Whisper, with the time of one check on a wake word's length of silence:
/// the check runs while a near miss waits at most 1.5 s, so the log shows at once whether it fits.
fn wake_check_again(args: &Args, threads: usize) -> Result<Box<dyn voice_assistant::norwegian::HearIn>> {
    use voice_assistant::norwegian::{HearIn, Norwegian, NorwegianFiles};
    let files = NorwegianFiles::fetch(&args.wake_check_again_model)?;
    let threads = args.wake_check_threads.clamp(1, threads);
    info!(model = %files.encoder().display(), threads, "loading whisper for the wake word check");
    let whisper = Norwegian::load(&files, threads)?;
    // A near miss's 2 s preroll at 24 kHz. Silence: a lower bound, as Whisper pads its input.
    whisper.hear_in(&[0; 48_000], "en");
    let start = Instant::now();
    whisper.hear_in(&[0; 48_000], "en");
    info!(took = ?start.elapsed(), "wake word check again warmed up");
    Ok(Box::new(whisper))
}

fn say(args: &Args) -> voice_assistant::tts::Say {
    voice_assistant::tts::Say { english: args.say_voice.clone(), norwegian: args.say_voice_no.clone() }
}

/// The Piper server, checked for the voices it is asked for.
fn piper(args: &Args) -> Result<WyomingTts> {
    let address = args.piper.clone().context("Piper speech needs `--piper host:port`")?;
    let piper = WyomingTts {
        address,
        english_voice: args.piper_voice_en.clone(),
        norwegian_voice: Some(args.piper_voice_no.clone()),
    };
    let voices = piper.voices().context("asking the Piper server for its voices")?;
    for wanted in [piper.english_voice.as_ref(), piper.norwegian_voice.as_ref()].into_iter().flatten() {
        match voices.iter().find(|(name, _)| name == wanted) {
            Some((_, true)) => {}
            // wyoming-piper downloads a known voice on first use.
            Some((_, false)) => {
                info!(voice = wanted, "piper voice downloads on first use")
            }
            None => anyhow::bail!("Piper at {} has no voice {wanted}", piper.address),
        }
    }
    info!(address = piper.address, voices = voices.len(), "piper connected");
    Ok(piper)
}

/// One English voice: called again for the voice that renders ahead.
fn english_voice(args: &Args, threads: usize) -> Result<Box<dyn Tts>> {
    Ok(match args.english_tts {
        EnglishTts::Say => Box::new(say(args)),
        EnglishTts::Piper => Box::new(piper(args)?),
        EnglishTts::Kokoro => {
            let kokoro = voice_assistant::kokoro::KokoroTts::new(&args.kokoro_url, &args.kokoro_voice);
            let voices = kokoro.voices().context("asking the Kokoro server for its voices")?;
            if !voices.iter().any(|v| v == kokoro.voice()) {
                anyhow::bail!("Kokoro at {} has no voice {}", args.kokoro_url, kokoro.voice());
            }
            info!(url = args.kokoro_url, voice = kokoro.voice(), "kokoro connected");
            Box::new(kokoro)
        }
        EnglishTts::KokoroOnnx => {
            let files = voice_assistant::kokoro::KokoroFiles::fetch(voice_assistant::kokoro::ONNX_REPO)?;
            info!(model = %files.model().display(), voice = args.kokoro_voice, threads, "loading kokoro");
            Box::new(voice_assistant::kokoro::KokoroOnnx::load(&files, &args.kokoro_voice, threads)?)
        }
        EnglishTts::Phonon => {
            let int8 = !args.phonon_f32;
            let files = voice_assistant::phonon::PhononFiles::fetch(&args.phonon_voice, int8)?;
            info!(model = %files.model().display(), voice = args.phonon_voice, int8, threads, "loading phonon");
            Box::new(voice_assistant::phonon::Phonon::load(&files, &args.phonon_voice, args.phonon_temperature, int8)?)
        }
    })
}

fn voices(args: &Args, threads: usize) -> Result<Voices> {
    let english = english_voice(args, threads)?;
    let norwegian: Box<dyn Tts> = match args.norwegian_tts {
        Some(NorwegianTts::Piper) => Box::new(piper(args)?),
        None if args.piper.is_some() && args.norwegian => Box::new(piper(args)?),
        _ => Box::new(say(args)),
    };
    let (mut renderer, mut often_spoken) = (None, Vec::new());
    let english: Box<dyn Tts> = match &args.speech_cache {
        Some(dir) => {
            let dir = dir.join(args.english_tts.voice(args).1);
            info!(dir = %dir.display(), "speech cache");
            // A voice of its own, so rendering ahead never holds up an answer.
            let ahead = CachedTts::new(english_voice(args, threads)?, Some(dir.clone()));
            often_spoken = ahead.most_spoken(OFTEN_SPOKEN);
            renderer = Some(Box::new(ahead) as Box<dyn Tts>);
            Box::new(CachedTts::new(english, Some(dir)))
        }
        None => english,
    };
    Ok(Voices { tts: Box::new(voice_assistant::tts::ByLanguage { english, norwegian }), renderer, often_spoken })
}

/// The assistant's settings. Loads the voice gender and Norwegian groceries models, in that order.
fn assistant_config(
    args: &Args,
    threads: usize,
    wake_listener: Option<Box<dyn Transcribe>>,
    renderer: Option<Box<dyn Tts>>,
    often_spoken: Vec<String>,
    shared: &Shared,
) -> Result<AssistantConfig> {
    Ok(AssistantConfig {
        wake_listener,
        wake_check_again: match args.wake_check_again {
            true => Some(wake_check_again(args, threads)?),
            false => None,
        },
        home: args.home.clone(),
        address: args.address.clone(),
        transit_stops: args.transit_stops.clone(),
        contact: args.contact.clone(),
        news_feeds: (args.news_feeds.clone(), args.news_feeds_no.clone()),
        price_area: args.price_area.clone(),
        home_assistant: args.home_assistant(),
        dump_utterances: args.dump_utterances.clone(),
        unhandled: shared.unhandled.clone(),
        learned: Some(shared.learned.clone()),
        timers_file: args.timers_file(),
        memory_file: args.memory_file(),
        speaker: args.speaker.clone(),
        room: args.room.clone(),
        honorific: args.honorific.clone(),
        honorific_female: args.honorific_female.clone(),
        voice_gender: match (&args.honorific, &args.honorific_female) {
            // Without the model everyone is addressed by `honorific`, as before.
            (Some(_), Some(_)) => match voice_assistant::voice_gender::VoiceGender::load(1) {
                Ok(model) => {
                    info!("telling male and female voices apart");
                    Some(Arc::new(model))
                }
                Err(error) => {
                    warn!(error = format!("{error:#}"), "no voice gender model; one honorific for all");
                    None
                }
            },
            (None, Some(_)) => anyhow::bail!("`--honorific-female` needs `--honorific`"),
            _ => None,
        },
        tv: args.tv.clone(),
        plex: args
            .plex_url
            .clone()
            .zip(args.plex_token.clone())
            .map(|(url, token)| voice_assistant::tv::Plex { url, token }),
        screen_url: args.screen_url.clone(),
        alerts: args.alerts,
        bedtime_light: args.bedtime_light,
        home_room: args.home_room.clone(),
        home_music: args.home_music.clone(),
        lockdown_music: args.lockdown_music.clone(),
        lockdown_volume: args.lockdown_volume,
        open_source_music: args.open_source_music.clone(),
        party: voice_engine::party::Party::new(match (&args.hue_bridge, &args.hue_app_key, &args.hue_client_key) {
            (Some(bridge), Some(app_key), Some(client_key)) => Some(voice_engine::party::HueConfig {
                bridge: bridge.clone(),
                app_key: app_key.clone(),
                client_key: client_key.clone(),
            }),
            _ => None,
        }),
        norwegian_groceries: args.norwegian_groceries,
        hear_again: args.hear_again,
        whisper: match args.norwegian_groceries || args.hear_again {
            true => {
                let files = voice_assistant::norwegian::NorwegianFiles::fetch(&args.norwegian_groceries_model)?;
                info!(
                    model = %files.encoder().display(),
                    groceries = args.norwegian_groceries,
                    hear_again = args.hear_again,
                    "loading whisper small"
                );
                let whisper = voice_assistant::norwegian::Norwegian::load(&files, threads)?;
                Some(Box::new(whisper) as Box<dyn voice_assistant::norwegian::HearIn>)
            }
            false => None,
        },
        activity: shared.activity.clone(),
        renderer,
        often_spoken,
        llm: args.llm_url.as_deref().map(|url| {
            info!(url, model = args.llm_model, "language model");
            voice_assistant::llm::Llm::new(
                url,
                &args.llm_model,
                args.llm_key.clone(),
                Duration::from_secs(args.llm_timeout_secs),
            )
        }),
        talk: args.chat_url.as_deref().filter(|_| args.llm_url.is_none()).map(|url| {
            info!(url, model = args.chat_model, threads = args.chat_threads, "chat model");
            voice_assistant::talk::Talk::new(
                url,
                &args.chat_model,
                args.chat_threads,
                Duration::from_secs(args.chat_timeout_secs),
            )
        }),
        wake: args.wake_word(),
    })
}

/// The engine's own wake word model, for a satellite that streams all the time.
fn server_wake(args: &Args) -> Result<Option<ServerWake>> {
    let Some(model) = &args.wake_model else {
        return Ok(None);
    };
    if !(0.0..1.0).contains(&args.wake_threshold) {
        anyhow::bail!("`--wake-threshold` is 0 to 1");
    }
    let models = voice_assistant::wakeword::WakeModels::load(model)?;
    info!(model = models.name, threshold = args.wake_threshold, check_from = args.wake_check_from, "wake word model");
    if args.wake_check_from.is_some_and(|from| !(0.0..args.wake_threshold).contains(&from)) {
        anyhow::bail!("`--wake-check-from` is from 0 up to `--wake-threshold`");
    }
    Ok(Some(ServerWake { models: Arc::new(models), threshold: args.wake_threshold, check_from: args.wake_check_from }))
}

/// The web page, the Wyoming server and the satellite, then the UDP audio until Ctrl-C.
async fn network(
    args: Args,
    threads: usize,
    processor: Box<dyn FrameProcessor>,
    handle: Option<AssistantHandle>,
    server_wake: Option<ServerWake>,
    shared: Shared,
) -> Result<()> {
    let cfg = Config {
        jitter_depth: args.jitter_depth,
        model_core: args.model_core,
        session_timeout: Duration::from_secs(args.session_timeout_secs),
    };
    let metrics = Arc::new(Metrics::default());
    let http = tokio::net::TcpListener::bind(args.metrics_bind).await.context("binding metrics listener")?;
    let speech = Arc::new(SpeechClips::default());
    if let (Some(dir), Some(days)) = (args.dump_utterances.clone(), args.dump_keep_days) {
        info!(dir = %dir.display(), days, "recordings kept");
        tokio::spawn(voice_engine::recordings::keep(dir, days));
    }
    let voice = args.english_tts.voice(&args).0;
    let version = option_env!("INNESTEMME_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    let web = args.web.then(|| web(&args, threads, &voice, version, handle.clone(), speech.clone(), &shared));
    tokio::spawn(serve_http(http, metrics.clone(), speech.clone(), web));
    if let Some(bind) = args.wyoming_bind {
        let assistant = handle.clone().context("`--wyoming-bind` needs `--processor assistant`")?;
        let listener = tokio::net::TcpListener::bind(bind).await.context("binding the Wyoming listener")?;
        let about = voice_engine::wyoming_server::About {
            version: version.to_owned(),
            listener: args.listener.name().to_owned(),
            voice,
        };
        info!(%bind, "wyoming server for Home Assistant");
        tokio::spawn(voice_engine::wyoming_server::serve(listener, assistant, about));
    }
    if let Some(address) = args.satellite.clone() {
        let assistant = handle.context("`--satellite` needs `--processor assistant`")?;
        let cfg = satellite_config(&args, address, server_wake)?;
        tokio::spawn(voice_engine::satellite::run(cfg, assistant, speech));
    }
    let transport = UdpTransport::bind(args.bind, 1 << 20, args.busy_poll_us).context("binding udp socket")?;
    info!(udp = %args.bind, metrics = %args.metrics_bind, "listening");
    serve(transport, processor, cfg, metrics, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

/// The page on the metrics port, with the hub and the control page.
fn web(
    args: &Args,
    threads: usize,
    voice: &str,
    version: &str,
    handle: Option<AssistantHandle>,
    speech: Arc<SpeechClips>,
    shared: &Shared,
) -> Arc<Web> {
    let about = serde_json::json!({
        "name": args.wake_name,
        "wake_words": args.satellite_wake_words,
        "voice": voice,
        "honorific": args.honorific,
        "honorific_female": args.honorific_female,
        "norwegian": args.norwegian,
        "language_model": args.llm_url.is_some(),
        "chat_model": args.chat_url.is_some() && args.llm_url.is_none(),
        "version": version,
        "listener": args.listener.name(),
        "wake_model": args.wake_model,
        "wake_threshold": args.wake_threshold,
        "wake_check_from": args.wake_check_from,
        "norwegian_groceries": args.norwegian_groceries,
        "hear_again": args.hear_again,
        "wake_check_again": args.wake_check_again,
        "answer_player": args.answer_player,
        "threads": threads,
        "speech_cache": args.speech_cache.as_ref().map(|dir| dir.display().to_string()),
    });
    info!(url = format!("http://{}/", args.metrics_bind), "web page");
    let hub = voice_engine::hub::Hub::new(args.home_assistant(), args.hub_faces.clone());
    info!(url = format!("http://{}/hub", args.metrics_bind), "hub page");
    let control = Arc::new(voice_engine::control::Control::new(args.home_assistant()));
    Arc::new(
        Web::new(args.wake_word(), about, handle, speech, shared.unhandled.clone())
            .with_hub(hub)
            .with_control(control)
            .with_learned(shared.learned.clone())
            .with_announce_token(args.announce_token.clone())
            .with_ask_token(args.ask_token.clone()),
    )
}

fn satellite_config(args: &Args, address: String, server_wake: Option<ServerWake>) -> Result<SatelliteConfig> {
    let key = args.satellite_key.as_deref().map(voice_esphome::frame::parse_key).transpose()?;
    let engine = SocketAddr::new(
        if args.bind.ip().is_unspecified() { [127, 0, 0, 1].into() } else { args.bind.ip() },
        args.bind.port(),
    );
    let answer_player = match &args.answer_player {
        Some(entity) => {
            let (url, token) = args
                .home_assistant()
                .context("`--answer-player` needs Home Assistant (`--ha-url` and `--ha-token`)")?;
            if args.answer_volume.is_some_and(|v| !(0.0..=1.0).contains(&v)) {
                anyhow::bail!("`--answer-volume` is 0 to 1");
            }
            Some(Arc::new(AnswerPlayer {
                ha: HomeAssistant::new(&url, &token),
                entity: entity.clone(),
                volume: args.answer_volume,
            }))
        }
        None => None,
    };
    Ok(SatelliteConfig {
        address,
        key,
        engine,
        public_url: args.public_url.clone(),
        http_port: args.metrics_bind.port(),
        stream_answers: args.satellite_stream,
        answer_player,
        wake_words: args.satellite_wake_words.clone(),
        server_wake,
        dump: args.dump_utterances.clone(),
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    use super::*;

    /// Every `*.yaml` under `dir`, at any depth.
    fn yaml_under(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let path = entry.path();
            if path.is_dir() {
                yaml_under(&path, found);
            } else if path.extension().is_some_and(|e| e == "yaml") {
                found.push(path);
            }
        }
    }

    /// The sample settings files go through the same layers as at startup, which refuse unknown keys
    /// and values an option cannot take. The root's other `config.*.yaml` are personal and git-ignored.
    #[test]
    fn sample_configs_parse() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = vec![root.join("config.example.yaml")];
        yaml_under(&root.join("scripts"), &mut files);
        assert!(files.len() >= 3, "{files:?}");
        for file in files {
            let raw: Vec<OsString> =
                ["voice-engine", "--config"].map(OsString::from).into_iter().chain([file.clone().into()]).collect();
            let layered = settings::layered(&Args::command(), &raw, &|_| None)
                .unwrap_or_else(|error| panic!("{}: {error:#}", file.display()));
            let matches = layered
                .apply(Args::command())
                .try_get_matches_from(raw)
                .unwrap_or_else(|error| panic!("{}: {error}", file.display()));
            Args::from_arg_matches(&matches).unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        }
    }
}
