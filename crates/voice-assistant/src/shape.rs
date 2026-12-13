//! The shape of heard words, from the words alone: whether they open like a request or a command,
//! are only sounds, a scrap, an acknowledgement, the room talking or a weather remark. The engine's
//! filters for speech without the name use these; `examples/intent_corpus.rs` prints them for each
//! heard text, so `scripts/corpus/compare.sh` shows when a change flips one on real speech.

use crate::intent::{self, Intent};

/// How requests open, after any "hey", "please" or the name: a command or a question. Talk from
/// the TV or the room mostly opens otherwise ("I'm...", "That's...", "The...").
const REQUEST_OPENINGS: &[&str] = &[
    "turn",
    "switch",
    "set",
    "start",
    "stop",
    "pause",
    "play",
    "resume",
    "cancel",
    "add",
    "remove",
    "put",
    "show",
    "showed",
    "tell",
    "give",
    "make",
    "open",
    "close",
    "lock",
    "unlock",
    "dim",
    "brighten",
    "raise",
    "lower",
    "increase",
    "decrease",
    "mute",
    "unmute",
    "skip",
    "next",
    "previous",
    "remind",
    "wake",
    "snooze",
    "find",
    "ring",
    "call",
    "check",
    "read",
    "arm",
    "disarm",
    "activate",
    "deactivate",
    "enable",
    "disable",
    "shuffle",
    "repeat",
    "louder",
    "quieter",
    "volume",
    "lights",
    "light",
    "timer",
    "music",
    "what",
    "what's",
    "whats",
    "when",
    "where",
    "who",
    "who's",
    "whos",
    "how",
    "how's",
    "hows",
    "why",
    "which",
    "is",
    "are",
    "do",
    "does",
    "can",
    "could",
    "would",
    "will",
    "should",
    "any",
    "slå",
    "skru",
    "sett",
    "spill",
    "stopp",
    "start",
    "vis",
    "fortell",
    "legg",
    "hva",
    "hvor",
    "hvem",
    "hvordan",
    "hvorfor",
    "når",
    "kan",
    "er",
];
const REQUEST_FILLER: &[&str] =
    &["hey", "hi", "ok", "okay", "please", "so", "um", "uh", "oh", "and", "now", "just", "hei", "kjære"];

/// Sounds, not words: what Parakeet hears in a breath or the end of the wake word.
/// "Mm-hmm." is heard as one word without its dash.
const SOUNDS: &[&str] = &[
    "oh", "ah", "uh", "um", "umm", "hm", "hmm", "hmmm", "mm", "mmm", "mhm", "mmhmm", "mhmm", "uhhuh", "er", "erm",
    "eh", "huh", "ooh", "aah",
];

/// Words that only take in what was said: "Okay.", "I suppose.", "Nice one." after an answer got a
/// chat answer each (6-13 Dec): "Say: what would you like to discuss next?"
const ACKNOWLEDGING: &[&str] = &[
    "okay", "ok", "yeah", "yes", "yep", "yup", "yah", "ya", "no", "nope", "nah", "right", "alright", "all", "sure",
    "cool", "nice", "great", "good", "fine", "perfect", "awesome", "lovely", "wow", "got", "it", "i", "see", "suppose",
    "guess", "one", "fair", "enough", "exactly", "true", "indeed", "agreed", "that's", "thats", "very", "well", "so",
    "oh", "ah", "then", "ja", "nei", "jo", "greit", "fint", "flott", "javel", "akkurat", "nettopp", "sant",
];

/// Whether `text` only takes in what was said, with no word of its own: an acknowledgement.
pub fn an_acknowledgement(text: &str) -> bool {
    let words = crate::dialog::words(text);
    !words.is_empty() && words.iter().all(|w| ACKNOWLEDGING.contains(&w.as_str()) || SOUNDS.contains(&w.as_str()))
}

/// Whether `text` holds only sounds. "Hey Jarvis" and a breath was heard as "Oh", and the chat
/// model answered it with chamomile tea (28 Nov).
pub fn only_sounds(text: &str) -> bool {
    crate::dialog::words(text).iter().all(|w| SOUNDS.contains(&w.as_str()))
}

/// Words that open a command for the house, not talk: what no rule takes with one of them is a
/// command misheard, and the chat model would pretend to do it ("Turn off the sticks." got "The
/// sticks are currently positioned where they need to be.", 27 Nov).
const COMMAND_OPENINGS: &[&str] = &[
    "turn", "switch", "dim", "brighten", "play", "pause", "resume", "skip", "mute", "unmute", "volume", "louder",
    "quieter", "lock", "unlock", "arm", "disarm", "shuffle", "slå", "skru", "spill",
];
/// Asking words before a command: "can you turn off ...".
const COMMAND_POLITE: &[&str] = &["can", "could", "would", "will", "you", "kan", "du"];

/// Whether `text` is a scrap of a request: one word at most besides fillers and sounds. A pause
/// after "Hey Jarvis" ends the turn early, and the chat model answered the scrap: "Wow." got "The
/// sheer resilience of a good cup of tea", "So" a Mozart concerto (30 Nov). The rest of the request
/// comes as the next utterance.
pub fn a_fragment(text: &str) -> bool {
    crate::dialog::words(text)
        .iter()
        .filter(|w| !SOUNDS.contains(&w.as_str()) && !REQUEST_FILLER.contains(&w.as_str()))
        .count()
        <= 1
}

/// Things of the house: a short sentence that names one and no rule takes is a command with its
/// opening cut or misheard ("Of all the lights." for "turn off all the lights", 29 Nov).
const HOUSE_THINGS: &[&str] = &[
    "light", "lights", "lamp", "lamps", "music", "song", "tv", "telly", "volume", "radio", "speaker", "speakers",
    "heater", "heating", "blinds", "curtains", "lys", "lyset", "lampe", "lampene", "musikk", "musikken",
];
/// Openings of talk about things rather than commands for them: "What's your favourite song?".
const TALK_OPENINGS: &[&str] = &[
    "what", "what's", "whats", "how", "why", "who", "when", "where", "which", "is", "are", "do", "does", "did", "tell",
    "i", "i'm", "im", "my", "we", "you", "it", "it's", "that", "this", "hva", "hvordan", "hvorfor", "jeg", "er",
];
/// Words past which a sentence naming a thing of the house is talk.
const HOUSE_COMMAND_MOST_WORDS: usize = 5;

/// Whether unrecognised words open like a command for the house, or are a short sentence that
/// names a thing of the house.
pub fn sounds_like_a_command(text: &str) -> bool {
    let words: Vec<String> = crate::dialog::words(text);
    let first = words.iter().find(|w| !REQUEST_FILLER.contains(&w.as_str()) && !COMMAND_POLITE.contains(&w.as_str()));
    if first.is_some_and(|w| COMMAND_OPENINGS.contains(&w.as_str())) {
        return true;
    }
    words.len() <= HOUSE_COMMAND_MOST_WORDS
        && words.iter().any(|w| HOUSE_THINGS.contains(&w.as_str()))
        && first.is_some_and(|w| !TALK_OPENINGS.contains(&w.as_str()))
}

/// Words in a follow-up without the name, past which it has to open like a request: a long
/// sentence that does not is the TV or the room.
const FOLLOW_UP_MOST_WORDS: usize = 8;

/// Speech in the follow-up window that is too long and does not open like a request.
pub fn room_talk(text: &str) -> bool {
    text.split_whitespace().count() > FOLLOW_UP_MOST_WORDS && !sounds_like_a_request(text)
}

/// Openings of a remark about the weather rather than a question about it: "It's cold!", "Det
/// regner.". Not "I", "you" or "we": "I want the weather", "you know what the weather is tomorrow".
const REMARK_OPENINGS: &[&str] = &[
    "it's", "its", "it", "that's", "thats", "that", "this", "there's", "i'm", "im", "we", "we're", "you're", "they",
    "they're", "he", "he's", "she", "she's", "my", "our", "his", "her", "their", "det", "det's",
];
/// Words before an opening that say nothing of it, besides `REQUEST_FILLER` and `SOUNDS`.
const REMARK_FILLER: &[&str] = &["well", "but", "yeah", "right", "brr"];

/// The sentences of `text`: a stop ends one only before a space or at the end, so "2.5 degrees"
/// stays whole ("Mr. Smith" does not).
fn sentences(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let next_blank = chars.peek().is_none_or(|(_, n)| n.is_whitespace());
        if matches!(c, '.' | '?' | '!') && next_blank {
            parts.push(&text[start..i + c.len_utf8()]);
            start = i + c.len_utf8();
        }
    }
    if start < text.len() {
        parts.push(&text[start..]);
    }
    parts
}

/// Whether a sentence of `text` that is a weather request is asked, not remarked: after a wake
/// without the name, the TV's "What do you like about pork? It's cold! Should I come here?" got the
/// weather (6 Dec). A question mark asks ("It's going to rain tomorrow?"), as does any other opening
/// ("Weather?", "Blir det regn i helgen?").
pub fn weather_asked(text: &str) -> bool {
    let remark = |sentence: &str| {
        let filler = |w: &str| REQUEST_FILLER.contains(&w) || REMARK_FILLER.contains(&w) || SOUNDS.contains(&w);
        let words = crate::dialog::words(sentence);
        // "Er" before det, den or du is the Norwegian "is" ("Er det kaldt ute"), else a hesitation.
        let opening = words.iter().position(|w| {
            !filler(w)
                || (w == "er"
                    && words
                        .iter()
                        .skip_while(|x| *x != w)
                        .nth(1)
                        .is_some_and(|n| ["det", "den", "du"].contains(&n.as_str())))
        });
        let mut words = words[opening.unwrap_or(words.len())..].iter().map(String::as_str).peekable();
        // "You know, it's going to rain." is a remark that opens with a filler of its own.
        if words.peek() == Some(&"you") {
            let mut after = words.clone();
            after.next();
            if after.peek() == Some(&"know") {
                after.next();
                words = after;
            }
        }
        !sentence.trim_end().ends_with('?') && words.next().is_some_and(|w| REMARK_OPENINGS.contains(&w))
    };
    sentences(text)
        .into_iter()
        .any(|sentence| matches!(intent::parse(sentence), Intent::Weather { .. }) && !remark(sentence))
}

/// Whether unrecognised speech opens like a request at all.
pub fn sounds_like_a_request(text: &str) -> bool {
    text.split_whitespace()
        .map(crate::dialog::normalize)
        .find(|w| !w.is_empty() && !REQUEST_FILLER.contains(&w.as_str()))
        .is_some_and(|w| REQUEST_OPENINGS.contains(&w.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unrecognised speech after wakes in the living room (unhandled log, 12-17 October 2026).
    #[test]
    fn replies_only_to_what_sounds_like_a_request() {
        for talk in [
            "I'm not a fan of the music video.",
            "Please allow me to sing.",
            "welcome to Tune-In.",
            "it's my one bike playlist.",
            "And clap!",
            "That's for you.",
            "Peace out.",
            "I can't hear you.",
            "I'm a big brother.",
            "Good attire in one minute.",
            "Right.",
            "",
        ] {
            assert!(!sounds_like_a_request(talk), "{talk}");
        }
        for request in [
            "Why are you laughing?",
            "Set a towel for 10 minutes.",
            "Turn on the kitchen.",
            "Hey, um, what's on tonight?",
            "Please dim the hall.",
            "Kan du skru på lyset?",
        ] {
            assert!(sounds_like_a_request(request), "{request}");
        }
    }

    #[test]
    fn commands_by_their_opening() {
        assert!(sounds_like_a_command("Turn off the sticks."));
        assert!(sounds_like_a_command("Can you please turn on the kitchen?"));
        assert!(sounds_like_a_command("Okay, play something nice."));
        assert!(!sounds_like_a_command("Tell me a joke."));
        assert!(!sounds_like_a_command("How are you feeling?"));
        assert!(!sounds_like_a_command("I feel sick."));
        assert!(sounds_like_a_command("Of all the lights."));
        assert!(sounds_like_a_command("The kitchen lamp."));
        assert!(!sounds_like_a_command("What's your favourite song?"));
        assert!(!sounds_like_a_command("I love this music."));
        assert!(!sounds_like_a_command("The soft glow of the lights in the evening is nice."));
    }

    #[test]
    fn fragments_after_the_wake_word() {
        assert!(a_fragment("Wow."));
        assert!(a_fragment("So"));
        assert!(a_fragment("And then"));
        assert!(a_fragment("Oh, um."));
        assert!(a_fragment("Increases"));
        assert!(!a_fragment("I'm bored."));
        assert!(!a_fragment("Tell me a joke."));
    }

    #[test]
    fn acknowledgements_after_an_answer() {
        for heard in
            ["Okay.", "Mm-hmm.", "Um nice one.", "I suppose.", "Yeah, cool.", "I see.", "That's good.", "Got it."]
        {
            assert!(an_acknowledgement(heard), "{heard}");
        }
        for said in ["I'm bored.", "Tell me a joke.", "Okay, what about tomorrow?", "Yes please, the kitchen.", ""] {
            assert!(!an_acknowledgement(said), "{said}");
        }
        assert!(only_sounds("Mm-hmm."));
    }

    #[test]
    fn weather_asked_or_remarked() {
        for asked in [
            "Weather?",
            "weather tomorrow",
            "Is it cold outside?",
            "Blir det regn i helgen?",
            "Rain tomorrow?",
            "I want the weather",
            "Er det kaldt ute",
            "it's going to rain tomorrow?",
        ] {
            assert!(weather_asked(asked), "{asked}");
        }
        for remark in [
            "What do you like about pork? It's cold! Should I come here?",
            "Well, it's raining.",
            "I'm cold.",
            "Okay, it's cold!",
            "Det regner.",
            "You know, it's going to rain tomorrow.",
            "We need rain.",
            "Er, it's freezing.",
            "It's 2.5 degrees outside.",
        ] {
            assert!(!weather_asked(remark), "{remark}");
        }
    }

    #[test]
    fn room_talk_in_the_follow_up() {
        assert!(room_talk("With a 40 year tariff for murdering his barn it 40 stop"));
        // The TV after a wake word without the name (Loki, 31 Oct): parsed as "volume up by 2".
        assert!(room_talk("Everyone knows that you'd mad. It weren't your fault that I is dead. Just because 2 bitches was giving you that."));
        assert!(!room_talk("And the kitchen too."));
        assert!(!room_talk("Turn on all the lights in the living room and the kitchen."));
        assert!(!room_talk("What is the temperature in the bedroom right now, please?"));
    }
}
