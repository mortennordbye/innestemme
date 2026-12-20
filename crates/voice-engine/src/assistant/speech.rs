//! Speaking answers: synthesis a sentence at a time, the follow-up window, announcements.

use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use tracing::{info, warn};
use voice_assistant::lang::Lang;
use voice_assistant::lockdown;
use voice_proto::SAMPLE_RATE;

use crate::activity;

use super::follow_up::ECHO_WINDOW;
use crate::activity::Outcome;

/// "What?" is about an answer said lately, not one from hours ago.
const SAY_AGAIN_WINDOW: Duration = Duration::from_secs(5 * 60);
use super::{AnnounceOn, Announcement, AssistantEvent, TurnEnd, Worker};

/// From queuing an answer to the speaker having played it: its length and this for the player to
/// start. Music started or stopped sooner cuts the announcement off.
pub(super) const ANSWER_START: Duration = Duration::from_millis(1500);

/// Where a sentence's speech starts (about -38 dBFS, above Kokoro's noise floor), and how much before
/// that is kept (10 ms).
const SPEECH_ONSET: u16 = 400;

const ONSET_LEAD: usize = SAMPLE_RATE as usize / 100;

/// What an answer has put out so far.
#[derive(Default)]
pub(super) struct Spoken {
    samples: usize,
    first: Option<Instant>,
}

impl Spoken {
    /// How long the audio put out plays.
    pub(super) fn duration(&self) -> Duration {
        Duration::from_secs_f32(self.samples as f32 / SAMPLE_RATE as f32)
    }

    /// Whether any audio went out.
    pub(super) fn started(&self) -> bool {
        self.first.is_some()
    }

    /// Adds what `other` put out after this.
    pub(super) fn extend(&mut self, other: Spoken) {
        self.samples += other.samples;
        self.first = self.first.or(other.first);
    }
}

pub(super) fn push(reply: &mut rtrb::Producer<i16>, pcm: &[i16]) {
    let n = pcm.len().min(reply.slots());
    if let Ok(chunk) = reply.write_chunk_uninit(n) {
        chunk.fill_from_iter(pcm[..n].iter().copied());
    }
}

impl Worker {
    /// Speaks an answer and opens the follow-up window.
    pub(super) fn say(&mut self, answer: String, lang: Lang, start: Instant) {
        self.interrupted.store(false, Relaxed);
        self.answer_named.store(false, Relaxed);
        // Not the chat model's answer: a reply without the name no longer goes on with it.
        self.conversation.last_talk = None;
        let answer = match &mut self.persona {
            Some(persona) if lang == Lang::English => persona.style(&answer, jiff::ZonedDateTime::now().hour() as u8),
            _ => answer,
        };
        self.said_again = false;
        self.last_answer = Some((Instant::now(), answer.clone()));
        self.emit(AssistantEvent::Answer { text: answer.clone() });
        let mut spoken = Spoken::default();
        self.speak(&answer, lang, &mut spoken);
        self.finish(spoken, start);
    }

    /// "What?": the last answer again, as it was spoken. Not a request of its own: the topic a
    /// follow-on goes on from, a chat, and a question asked back all stay as they were, and it is
    /// no failure to learn from.
    pub(super) fn say_again(&mut self, text: &str, lang: Lang, start: Instant) {
        let answer = self.last_said(lang);
        // Said by the chat model, a look-up or a note: none of it goes into the speech cache now.
        let sentences = answer.split_inclusive(['.', '?', '!']).map(str::trim).filter(|s| !s.is_empty());
        self.live.extend(sentences.map(str::to_owned));
        self.emit(AssistantEvent::Heard { text: text.to_owned(), words: true });
        let turn = self.turn_for(text, Some(answer.clone()), Outcome::Answered, start);
        info!(request = text, answer, ?lang, skill = turn.skill, after = ?start.elapsed(), "saying again");
        self.turn = Some(turn);
        self.emit(AssistantEvent::Answer { text: answer.clone() });
        let mut spoken = Spoken::default();
        self.speak(&answer, lang, &mut spoken);
        self.finish(spoken, start);
    }

    /// The last answer, if it is recent enough to be the one asked about.
    pub(super) fn last_said(&self, lang: Lang) -> String {
        match &self.last_answer {
            Some((at, answer)) if at.elapsed() < SAY_AGAIN_WINDOW => answer.clone(),
            _ if lang == Lang::Norwegian => "Jeg har ikke sagt noe nylig.".into(),
            _ => "I haven't said anything lately.".into(),
        }
    }

    /// Audio goes to the speaker as it is synthesized, a sentence at a time.
    pub(super) fn speak(&mut self, text: &str, lang: Lang, spoken: &mut Spoken) {
        self.said.retain(|(at, _)| at.elapsed() < ECHO_WINDOW);
        self.said.push_back((Instant::now(), text.to_owned()));
        if self.config.wake.in_wake_word(text) {
            self.answer_named.store(true, Relaxed);
        }
        let (reply, events, tts, live, interrupted) =
            (&mut self.reply, &self.events, &mut self.tts, &self.live, &self.interrupted);
        for sentence in text.split_inclusive(['.', '?', '!']).map(str::trim).filter(|s| !s.is_empty()) {
            if interrupted.load(Relaxed) {
                info!("answer interrupted");
                break;
            }
            let dark = lockdown::threat_sentence(sentence);
            // The dark voice trims its own onset and keeps the pause it opens with.
            let mut started = dark;
            let mut sink = |pcm: &[i16]| {
                // The rest of the sentence being synthesized when the answer was interrupted.
                if interrupted.load(Relaxed) {
                    return;
                }
                // Kokoro opens each sentence with 50-90 ms of silence, heard as a slower answer.
                let pcm = match started {
                    true => pcm,
                    false => match pcm.iter().position(|s| s.unsigned_abs() > SPEECH_ONSET) {
                        Some(onset) => &pcm[onset.saturating_sub(ONSET_LEAD)..],
                        None => return,
                    },
                };
                started = true;
                spoken.first.get_or_insert_with(Instant::now);
                spoken.samples += pcm.len();
                push(reply, pcm);
                let _ = events.send(AssistantEvent::Speech(pcm.into()));
            };
            let result = if dark {
                // Whole, so the effect can stretch it: from the cache, it takes no time.
                let mut pcm = Vec::new();
                let result = tts.speak(sentence, lang, &mut |p| pcm.extend_from_slice(p));
                let start = pcm.iter().position(|s| s.unsigned_abs() > SPEECH_ONSET).unwrap_or(pcm.len());
                sink(&voice_assistant::tts::darken(&pcm[start.saturating_sub(ONSET_LEAD)..]));
                result
            } else if live.contains(sentence) {
                tts.speak_live(sentence, lang, &mut sink)
            } else {
                tts.speak(sentence, lang, &mut sink)
            };
            if let Err(error) = result {
                warn!(%error, "speech synthesis failed");
            }
        }
    }

    /// Text spoken elsewhere (Home Assistant's Wyoming client): the whole speech at 24 kHz, a
    /// sentence at a time like an answer, so sentences rendered ahead come from the speech cache.
    pub(super) fn synthesize(&mut self, text: &str) -> Vec<i16> {
        let mut out = Vec::new();
        for sentence in text.split_inclusive(['.', '?', '!']).map(str::trim).filter(|s| !s.is_empty()) {
            let mut pcm = Vec::new();
            if let Err(error) = self.tts.speak(sentence, Lang::English, &mut |p| pcm.extend_from_slice(p)) {
                warn!(%error, "speech synthesis failed");
                continue;
            }
            // Kokoro opens each sentence with 50-90 ms of silence, heard as a slower answer.
            let onset = pcm.iter().position(|s| s.unsigned_abs() > SPEECH_ONSET).unwrap_or(pcm.len());
            out.extend_from_slice(&pcm[onset.saturating_sub(ONSET_LEAD)..]);
        }
        out
    }

    pub(super) fn finish(&mut self, spoken: Spoken, start: Instant) {
        self.live.clear();
        let seconds = spoken.samples as f32 / SAMPLE_RATE as f32;
        // `after_speech`: from the end of the speaker's words to the first audio of the answer.
        let after_speech = self.speech_ended.take().zip(spoken.first).map(|(ended, first)| first - ended);
        let first_audio_after = spoken.first.map(|first| first - start);
        info!(?first_audio_after, ?after_speech, done_after = ?start.elapsed(), seconds, "spoken");
        if let Some(turn) = self.turn.take() {
            self.config
                .activity
                .record(activity::Turn { after_ms: after_speech.map(|d| d.as_millis() as u64), ..turn });
        }
        self.end_turn(TurnEnd::Spoken { seconds });
    }

    /// Speaks outside a conversation (a timer ran out, a reminder, a warning), after a chime, where
    /// answers play. On 19 Dec the Voice PE stopped its own announcement of "Your 5 minute timer
    /// is done." after 0 bytes; the answer player plays every answer without trouble.
    pub(super) fn announce(&mut self, text: &str, chime: Vec<i16>, lang: Lang) {
        self.announce_on(text, chime, lang, AnnounceOn::AnswerPlayer, false);
    }

    /// `live`: text from outside (Home Assistant's) goes through `speak_live`, never into the
    /// speech cache: it is anything at all, and each one would stay on disk.
    fn announce_on(&mut self, text: &str, chime: Vec<i16>, lang: Lang, on: AnnounceOn, live: bool) {
        // Deaf while it plays, like an answer.
        self.busy.store(true, Relaxed);
        // The device's echo cancelling does not take out another speaker: heard back in a
        // follow-up window, "Your 5 minute timer is done." would be a request.
        self.said.retain(|(at, _)| at.elapsed() < ECHO_WINDOW);
        self.said.push_back((Instant::now(), text.to_owned()));
        let mut audio = chime;
        let mut sink = |pcm: &[i16]| audio.extend_from_slice(pcm);
        let spoken = match live {
            false => self.tts.speak(text, lang, &mut sink),
            true => self.tts.speak_live(text, lang, &mut sink),
        };
        if let Err(error) = spoken {
            warn!(%error, "speech synthesis failed");
        }
        push(&mut self.reply, &audio);
        self.busy.store(false, Relaxed);
        self.emit(AssistantEvent::Announcement { text: text.to_owned(), audio: audio.into(), on });
    }

    /// Speaks what Home Assistant sent, where answers play or on a room's speaker. A room without
    /// one, or Home Assistant not answering, falls back to where answers play: an announcement
    /// heard in the wrong room beats one not heard.
    pub(super) fn announce_from_home(&mut self, announcement: Announcement) {
        let on = match (&announcement.player, &announcement.room, &self.home_assistant) {
            (Some(player), _, _) => AnnounceOn::Player(player.clone()),
            (None, Some(room), Some(ha)) => match voice_assistant::ha::announcer_in(ha, room) {
                Ok(Some(player)) => AnnounceOn::Player(player),
                Ok(None) => {
                    warn!(room, "no speaker that announces in that room; using the answer speaker");
                    AnnounceOn::AnswerPlayer
                }
                Err(error) => {
                    warn!(error = format!("{error:#}"), room, "could not find the room's speaker");
                    AnnounceOn::AnswerPlayer
                }
            },
            _ => AnnounceOn::AnswerPlayer,
        };
        info!(text = crate::web::one_line(&announcement.text), ?on, "announcement from Home Assistant");
        self.announce_on(&announcement.text, Vec::new(), announcement.lang, on, true);
    }

    pub(super) fn play(&mut self, pcm: &[i16]) {
        push(&mut self.reply, pcm);
    }
}
