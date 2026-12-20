//! A short request said to the assistant that the rules do not know, heard again by Whisper small
//! in English (`hear-again`). From 13 to 20 Dec the listener heard "Good night" across the room as
//! "You might." and "Unite.", "I'm leaving" as "I'm a leave with you.", "Stop!" as "Um" and "Play
//! some music" as "Place a music.", and the chat model answered the wrong words ("I find that a
//! crisp autumn day in Oslo is quite something."). Whisper heard each of them right, in 0.4 s on an
//! M4 Pro. It writes its own words for sounds ("(whooshing)", "[INAUDIBLE]"), and on the TV it
//! makes up whole sentences, so it is asked only about words said to the assistant.

use std::time::Instant;

use tracing::info;
use voice_assistant::dialog::{phrase, words};
use voice_assistant::intent::{self, Intent};
use voice_assistant::lang::Lang;
use voice_proto::SAMPLE_RATE;

use super::Worker;

/// More words are a sentence, not a command heard wrong: the room, the TV, or open talk.
const MOST_WORDS: usize = 8;
/// Longer audio holds more than a short command, and gives Whisper the most to make up and the
/// worker the longest wait (0.4 s median for these requests on an M4 Pro, 1.7 s at most).
const MOST_SECONDS: f32 = 5.0;
/// How alike two transcripts of the same speech must be (1 the same letters, 0 nothing in common)
/// to be the same words: "That's a quiet night." and "That's a good night" are; "Push and bats."
/// and "Horses!" are not.
const SAME_WORDS: f32 = 0.5;

/// What hearing again made of a request.
pub(super) struct Again {
    /// The request to act on: Whisper's words when they are a request the rules know.
    pub(super) request: String,
    /// `request` is Whisper's.
    pub(super) used: bool,
    /// The two listeners heard different words and neither is a known request, or Whisper heard
    /// only sounds: misheard, for "Sorry, I didn't get that." rather than the chat model.
    pub(super) unclear: bool,
}

impl Worker {
    /// `request` as heard again when it is said to the assistant (`said_to_us`), short, not a
    /// known request, nor a learned correction, and no question waits for a free answer. A weather
    /// request with a place is heard again too: "What is the weather outside?" came out "What is
    /// the weather at sign?" and got the weather in a place called Sign.
    pub(super) fn hear_again(&self, request: String, audio: &[i16], lang: Lang, said_to_us: bool) -> Again {
        let keep = |request| Again { request, used: false, unclear: false };
        let Some(whisper) = self.config.whisper.as_ref().filter(|_| self.config.hear_again) else {
            return keep(request);
        };
        // Norwegian comes later: told it is English, Whisper translates.
        let seconds = audio.len() as f32 / SAMPLE_RATE as f32;
        if audio.is_empty() || seconds > MOST_SECONDS || lang != Lang::English {
            return keep(request);
        }
        if self.previewing || !said_to_us || self.awaiting().is_some() {
            return keep(request);
        }
        let count = words(&request).len();
        if count == 0 || count > MOST_WORDS || self.config.learned.as_ref().is_some_and(|l| l.meant(&request).is_some())
        {
            return keep(request);
        }
        let parsed = intent::parse(&request);
        let place = matches!(parsed, Intent::Weather { place: Some(_), .. });
        if parsed != Intent::Unknown && !place {
            return keep(request);
        }
        let start = Instant::now();
        let heard = whisper.hear_in(audio, "en");
        let again = self.config.wake.strip(&heard).unwrap_or_else(|| heard.clone());
        let again = self.config.wake.drop_trailing(&again);
        let sounds = only_sounds(&again);
        let parsed_again = if sounds { Intent::Unknown } else { intent::parse(&again) };
        let used = match (&parsed, &parsed_again) {
            (_, Intent::Unknown) => false,
            // Another place, or none: Whisper spells names the other listener did not know.
            (Intent::Weather { .. }, Intent::Weather { .. }) => parsed_again != parsed,
            (Intent::Weather { .. }, _) => false,
            _ => true,
        };
        let unclear = !used && !place && (sounds || !alike(&request, &again));
        info!(heard = request, again = heard, used, unclear, took = ?start.elapsed(), "heard again");
        match used {
            true => Again { request: again, used, unclear: false },
            false => Again { request, used, unclear },
        }
    }
}

/// Nothing but Whisper's marks for sounds: "(whooshing) (static)", "[INAUDIBLE]", "*Spanish*",
/// "-", or nothing at all.
fn only_sounds(text: &str) -> bool {
    let mut words = String::new();
    let mut inside: Option<char> = None;
    for c in text.chars() {
        match (inside, c) {
            (None, '(') => inside = Some(')'),
            (None, '[') => inside = Some(']'),
            (None, '*') => inside = Some('*'),
            (Some(end), c) if c == end => inside = None,
            (Some(_), _) => {}
            (None, c) => words.push(c),
        }
    }
    !words.chars().any(char::is_alphanumeric)
}

fn alike(a: &str, b: &str) -> bool {
    voice_assistant::names::similarity(&phrase(a), &phrase(b)) >= SAME_WORDS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whispers_marks_for_sounds_are_no_words() {
        for text in ["(whooshing) (static)", "[INAUDIBLE]", "*Spanish*", "- ", "", "[Sounds of a car]"] {
            assert!(only_sounds(text), "{text}");
        }
        for text in ["Stop!", "Good night.", "(laughs) Good night."] {
            assert!(!only_sounds(text), "{text}");
        }
    }

    #[test]
    fn the_same_words_heard_twice_are_alike() {
        assert!(alike("Have you missed me?", "Have you missed me?"));
        assert!(alike("That's a quiet night.", "That's a good night"));
        assert!(!alike("Push and bats.", "Horses!"));
        assert!(!alike("Take my phone.", "Washington."));
    }
}
