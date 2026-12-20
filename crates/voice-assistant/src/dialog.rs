//! The wake word: the assistant's name (a name, "Homie" by default) as transcribers write it, and
//! the request after it.

/// Lower case, letters, digits and apostrophes only.
pub fn normalize(word: &str) -> String {
    word.chars().filter(|c| c.is_alphanumeric() || *c == '\'').flat_map(char::to_lowercase).collect()
}

/// The normalised words of `text`, without the ones that were only punctuation.
pub fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(normalize).filter(|w| !w.is_empty()).collect()
}

/// The normalised words of `text` with one space between them.
pub fn phrase(text: &str) -> String {
    words(text).join(" ")
}

/// What stops an answer while it plays ("Jarvis, stop", "be quiet").
const STOP_PHRASES: &[&str] = &[
    "stop",
    "stop it",
    "stop talking",
    "be quiet",
    "quiet",
    "shut up",
    "enough",
    "that's enough",
    "cancel",
    "stopp",
    "slutt",
    "hold kjeft",
    "ti stille",
];

/// What follows a stop that makes it a request: "stop the music", "cancel my timer".
const STOP_OBJECTS: &[&str] =
    &["the", "my", "a", "all", "music", "timer", "timers", "alarm", "song", "party", "tv", "radio", "playing"];

/// The words without "please" and without a word said again right after itself ("stop stop").
fn plain(words: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for word in words.iter().filter(|w| *w != "please") {
        if kept.last() != Some(word) {
            kept.push(word.clone());
        }
    }
    kept
}

fn is_stop_words(words: &[String]) -> bool {
    STOP_PHRASES.contains(&plain(words).join(" ").as_str())
}

/// Whether `words` open with a stop phrase that no object follows: after it may come the echo of
/// the answer, which is not a request.
fn stop_first(words: &[String]) -> bool {
    let words = plain(words);
    (1..=words.len().min(3))
        .any(|n| is_stop_words(&words[..n]) && words.get(n).is_none_or(|next| !STOP_OBJECTS.contains(&next.as_str())))
}

/// Whether `text` is a stop phrase and nothing else ("Stop.", "Stop, stop!", "Please be quiet.").
pub fn is_stop(text: &str) -> bool {
    is_stop_words(&words(text))
}

/// Ways transcribers write known names. An explicit list rather than an edit distance, which would
/// also match common words. For Freya, "fredag" (Friday) and "fela" (fiddle) are close
/// mishearings but everyday Norwegian, so they are left out; for Homie, so is "home". "Dorvis" is
/// from the name check (27 Nov).
const SPELLINGS: &[(&str, &[&str])] = &[
    (
        "jarvis",
        &[
            "jarvis", "jarvis's", "jarvis'", "jarris", "jervis", "jarvus", "jarviss", "jarves", "javis", "jaris",
            "jarvas", "jarviz", "jarvice", "jarbis", "charvis", "jervis's", "darvis", "jargis", "ajaris", "dorvis",
            "dravis", "hejaris",
        ],
    ),
    ("homie", &["homie", "homies", "homie's", "homey", "homy", "homi", "hommie", "homee", "homeie"]),
    (
        "freya",
        &[
            "freya", "freyas", "freya's", "freja", "freia", "freyja", "fraya", "freyah", "frøya", "froya", "frea",
            "frela", "frala", "friar", "freyer", "freyr", "fria", "threa", "fraia",
        ],
    ),
];

/// How near a word in a wake word's audio must be to the name to count as it (`names::similarity`:
/// letters to change, over the longer word), right after a call and anywhere. Only for
/// names with recordings to set it by: for Homie, "home" is 0.8; for Freya, "Hei fra" is 0.6.
/// Jarvis: in the 591 wake word recordings of 21 Nov to 20 Dec the spellings found the name in 134
/// and these in 22 more, and none of the 608 checks without the name (Loki 13-20 Dec, mostly the TV)
/// had such a word. After a call, half: "Hey darkness" (0.38) stays the song; 0.55 would keep out
/// "Hey Chris" and "Hey Jamie" (0.5), never heard in those checks, and lose 9 real wake words ("Hey
/// Jerus.", "Hey Darmus."). Anywhere, close: "jars" (0.67) is a word of its own.
const NEAR: &[(&str, f32, f32)] = &[("jarvis", 0.5, 0.8)];

/// Words that call someone by name. Not the other greetings: "That's okay. Chris said ..." holds no
/// call.
const CALLS: &[&str] = &["hey", "hei", "hi", "hai", "hay", "hallo", "hello"];

/// Everyday words a transcriber writes for the name in a wake word ("Hey German."). They count only
/// right after a greeting and only in the wake word's own audio, which the wake word model already
/// scored as a near miss.
/// "Hey Jerry Bus." (10 Dec).
const AFTER_GREETING: &[(&str, &[&str])] = &[("jarvis", &["german", "germans", "drivers", "doris", "james", "jerry"])];

/// The assistant's name as the transcript shows it: the name itself plus known spellings.
#[derive(Clone, Debug)]
pub struct WakeWord {
    name: String,
    spellings: Vec<String>,
    after_greeting: &'static [&'static str],
    /// How near a word must be to count as the name, after a call and anywhere; only for names with
    /// recordings to set it by.
    near: Option<(f32, f32)>,
}

impl Default for WakeWord {
    fn default() -> Self {
        Self::new("Homie")
    }
}

impl WakeWord {
    pub fn new(name: &str) -> Self {
        let key = normalize(name);
        let mut spellings = vec![key.clone()];
        if let Some((_, known)) = SPELLINGS.iter().find(|(k, _)| *k == key) {
            spellings.extend(known.iter().map(|s| s.to_string()));
        }
        let after_greeting = AFTER_GREETING.iter().find(|(k, _)| *k == key).map_or(&[][..], |(_, words)| *words);
        let near = NEAR.iter().find(|(k, ..)| *k == key).map(|&(_, called, anywhere)| (called, anywhere));
        Self { name: name.to_owned(), spellings, after_greeting, near }
    }

    /// Adds ways a transcriber writes the name, beyond the built-in ones.
    pub fn with_spellings(mut self, extra: &[String]) -> Self {
        for spelling in extra.iter().map(|s| normalize(s)).filter(|s| !s.is_empty()) {
            if !self.spellings.contains(&spelling) {
                self.spellings.push(spelling);
            }
        }
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether `text` is a stop said to the assistant: a stop phrase right before the name that
    /// ends it ("Stop, Jarvis", "Stop, hey Jarvis"), or one right after the name ("Jarvis, stop",
    /// "Jarvis, stop stop", then the answer's echo). Over an answer most of the audio is its echo,
    /// so a stop word elsewhere ("a quiet evening") is the answer, and "Jarvis, stop the music" is
    /// a request.
    pub fn stop_with_name(&self, text: &str) -> bool {
        let words = words(text);
        self.name_positions(&words).into_iter().any(|i| {
            let mut before = &words[..i];
            if before.last().is_some_and(|w| is_greeting(w)) {
                before = &before[..before.len() - 1];
            }
            let ends = i + 1 == words.len();
            let before = ends && (1..=before.len().min(3)).any(|n| is_stop_words(&before[before.len() - n..]));
            before || stop_first(&words[i + 1..])
        })
    }

    /// Where the name is in `words`: one of its spellings, an everyday word it is heard as right
    /// after a greeting, or a word near it.
    fn name_positions(&self, words: &[String]) -> Vec<usize> {
        (0..words.len())
            .filter(|&i| {
                let greeted = i > 0 && is_greeting(&words[i - 1]);
                let called = i > 0 && CALLS.contains(&words[i - 1].as_str());
                self.matches(&words[i])
                    || (greeted && self.after_greeting.contains(&words[i].as_str()))
                    || self.near_name(&words[i], called)
            })
            .collect()
    }

    /// A word that starts with the name's sound and is near it: the transcriber writes the name in
    /// new ways all the time ("Hey Jarmas.", "Hey Jerus.", "Hey Jordis."), too many to list.
    fn near_name(&self, word: &str, called: bool) -> bool {
        let Some((after_call, anywhere)) = self.near else { return false };
        let letters = |text: &str| -> String {
            text.chars().filter(|c| c.is_alphabetic()).flat_map(char::to_lowercase).collect()
        };
        let (name, word) = (letters(&self.name), letters(word));
        let sound = |c: Option<char>| match c {
            Some('j' | 'd' | 'g' | 'c') => Some('j'),
            c => c,
        };
        let near = if called { after_call } else { anywhere };
        sound(word.chars().next()) == sound(name.chars().next()) && crate::names::similarity(&word, &name) >= near
    }

    /// `word` is normalized. Also true for greeting and name written as one word ("heyhomie").
    pub fn matches(&self, word: &str) -> bool {
        let is_name = |w: &str| self.spellings.iter().any(|s| s == w);
        is_name(word)
            || ["hey", "hei", "hi", "hai", "hallo", "hello"].iter().any(|g| word.strip_prefix(g).is_some_and(is_name))
    }

    /// Whether the transcript of a wake word's audio holds the name: as anywhere else, or as one of
    /// the everyday words it is heard as right after a greeting.
    pub fn in_wake_word(&self, text: &str) -> bool {
        let words: Vec<String> = text.split_whitespace().map(normalize).collect();
        !self.name_positions(&words).is_empty()
    }

    /// As `in_wake_word`, for a listener that writes names as they are (Whisper): neither the
    /// everyday words Parakeet writes for the name nor names half like it after a call, which to
    /// Whisper are those names ("Hey, Jerry!", "Hi, James." on TV); only words close to it.
    pub fn in_wake_word_as_written(&self, text: &str) -> bool {
        text.split_whitespace().map(normalize).any(|word| self.matches(&word) || self.near_name(&word, false))
    }

    /// For a whole transcribed utterance: `Some(request)` when it starts with the name, possibly
    /// after a greeting ("hey", "hei", ...). The request is empty when only the name was said.
    pub fn strip(&self, text: &str) -> Option<String> {
        let words: Vec<&str> = text.split_whitespace().collect();
        // The name within the first few words. Before it: greetings, or at most two other words,
        // which covers a misheard first try ("Hey, from. Hey, Homie!") without waking on the name
        // mid-sentence.
        let at = words.iter().take(5).position(|w| self.matches(&normalize(w)))?;
        let others = words[..at].iter().filter(|w| !is_greeting(&normalize(w))).count();
        if others > 2 {
            return None;
        }
        let rest = words[at + 1..].join(" ").trim_start_matches([',', '.', '!', '?', ' ']).to_owned();
        // "Good morning, Jarvis" and "good night Jarvis" are requests said before the name.
        let before: Vec<String> = words[..at].iter().map(|w| normalize(w)).collect();
        let greets = matches!(
            before.iter().map(String::as_str).collect::<Vec<_>>().as_slice(),
            ["good", "morning" | "evening" | "afternoon" | "night"] | ["god", "morgen" | "kveld" | "natt"]
        );
        if rest.is_empty() && greets {
            return Some(words[..at].join(" ").trim_end_matches([',', '.', '!', '?']).to_owned());
        }
        Some(rest)
    }

    /// The request without the name said at its end: "what time is it, Jarvis" is "what time is it".
    pub fn drop_trailing(&self, text: &str) -> String {
        let words: Vec<&str> = text.split_whitespace().collect();
        // "Hva er været på Frøya" with the name Freya: after a preposition the word is a place or
        // a thing, unless a comma sets the name apart.
        let after_preposition = words.len() >= 2 && {
            let before = words[words.len() - 2];
            !before.ends_with(',')
                && [
                    "på", "i", "in", "at", "to", "til", "from", "fra", "for", "of", "av", "near", "ved", "about", "om",
                    "with", "med",
                ]
                .contains(&normalize(before).as_str())
        };
        match words.split_last() {
            Some((last, rest)) if !rest.is_empty() && !after_preposition && self.matches(&normalize(last)) => {
                let tail = last.trim_start_matches(|c: char| c.is_alphanumeric() || c == '\'');
                let rest = rest.join(" ");
                format!("{}{tail}", rest.trim_end_matches([',', ' ']))
            }
            _ => text.to_owned(),
        }
    }
}

/// Words that may come before the name: "hei Freya", "hi Freya", "god morgen Freya".
pub fn is_greeting(word: &str) -> bool {
    matches!(
        word,
        "hey"
            | "hei"
            | "hi"
            | "high"
            | "hai"
            | "hay"
            | "heia"
            | "heisann"
            | "hallo"
            | "hello"
            | "ok"
            | "okay"
            | "god"
            | "good"
            | "morgen"
            | "morning"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_counts_only_next_to_the_name() {
        let wake = WakeWord::new("Jarvis");
        for said in [
            "Jarvis, stop!",
            "Hey Jarvis. Stop it.",
            "Jarvis, that's enough.",
            "Stop, Jarvis.",
            "Hold kjeft, Jarvis",
            "Jarvis stop once upon a",
            "Jarvis, stop, stop.",
            "Jarvis, please stop.",
            "Stop, hey Jarvis.",
            "Hey drivers, stop.",
        ] {
            assert!(wake.stop_with_name(said), "{said}");
        }
        for said in [
            "for a quiet evening at home. Jarvis",
            "Jarvis, stop the music",
            "Jarvis, cancel the timer",
            "quiet evening Jarvis",
            "Hey Jarvis.",
            "Stop. Jarvis, what time is it",
        ] {
            assert!(!wake.stop_with_name(said), "{said}");
        }
    }

    #[test]
    fn a_stop_alone_is_a_stop_phrase_and_nothing_else() {
        for said in ["Stop.", "Stop! Stop!", "Please be quiet.", "That's enough.", "Stopp."] {
            assert!(is_stop(said), "{said}");
        }
        for said in ["Stop the music.", "Stop the timer", "Bus stop", "Quiet music"] {
            assert!(!is_stop(said), "{said}");
        }
    }

    /// Parakeet on the living room Voice PE's wake words (`examples/wake_text.rs`).
    #[test]
    fn hears_jarvis_as_parakeet_writes_it() {
        let wake = WakeWord::new("Jarvis");
        for heard in [
            "Hey Jarvis.",
            "Hey Jarris.",
            "Hey Jervis.",
            "Kate Jarvis.",
            "Hey, Jarvis, play.",
            "heyjarvis",
            "Hey Jaris.",
        ] {
            assert!(heard.split_whitespace().any(|w| wake.matches(&normalize(w))), "{heard}");
        }
        assert!(!"That's my parents.".split_whitespace().any(|w| wake.matches(&normalize(w))));
    }

    /// Wake words Parakeet heard as everyday words (Loki, 27-31 Oct).
    #[test]
    fn hears_jarvis_in_a_wake_word() {
        let wake = WakeWord::new("Jarvis");
        for heard in [
            "Hey German.",
            "Hey Germans.",
            "Hey drivers!",
            "Hey Darvis.",
            "Hey, Jarvis.",
            "Hey Jargis.",
            "Ajaris",
            "Hey Doris.",
            "Hey James.",
            // The name check, 27 Nov.
            "Scratch. Hey Dorvis.",
            // 8 and 10 Dec.
            "Hejaris",
            "How do you like Eve? Hey Jerry Bus.",
            // Near the name (21 Nov to 15 Dec): Whisper heard "Hey Jarvis" in the same audio.
            "Hey, Jarmas.",
            "Hey Jerus.",
            "Hey Jarrus.",
            "Hey Jordis.",
            "Hey Darbies.",
            "Hey Jarvin.",
            "Hey Jorvis. What's up?",
            "Hi Daris.",
            "Hey Jardus.",
            "Jardis.",
        ] {
            assert!(wake.in_wake_word(heard), "{heard}");
        }
        for heard in ["German.", "The drivers are late.", "Doris called.", "Yeah.", "", "Hey there.", "Jerry called."] {
            assert!(!wake.in_wake_word(heard), "{heard}");
        }
        // Not near enough, or not the name's sound.
        for heard in [
            "Hello darkness, my old friend.",
            "Hey guys.",
            "Hey darling.",
            "Hey Dennis.",
            "Pass me the jars.",
            "That's okay. Davis said so.",
            "Good morning, Jamie.",
        ] {
            assert!(!wake.in_wake_word(heard), "{heard}");
        }
        // What the name check heard in wake words without the name (Loki, 13-20 Dec, mostly the TV).
        for heard in [
            "Things prompted.",
            "us on the first day and he thought that we could",
            "Welcome to Happy Sheriff Solid.",
            "Hey, the husband's a bushel woman.",
            "Hey Auntie.",
            "Casa de Sharman will be",
            "I've got a deuce and drop.",
            "Fusban may answer.",
            "Spileren song Enrock Metani.",
            "Data Gambling Party.",
        ] {
            assert!(!wake.in_wake_word(heard), "{heard}");
        }
        // Elsewhere they are the words they are.
        assert_eq!(wake.strip("Hey German, how are you?"), None);
        assert!(!WakeWord::new("Homie").in_wake_word("Hey German."));
        // Whisper writes names as they are.
        assert!(!wake.in_wake_word_as_written("Hey, Jerry!"));
        assert!(!wake.in_wake_word_as_written("Hi, James."));
        assert!(wake.in_wake_word_as_written("Hey, Jarvis."));
        assert!(wake.in_wake_word_as_written("Okay. Jardis."));
        assert!(!wake.in_wake_word_as_written("Hey Chris."));
        // Names without recordings to set the bounds by take no near words.
        for (name, heard) in
            [("Homie", "Welcome home."), ("Homie", "Hey Howie."), ("Freya", "Hei fra stua."), ("Freya", "God fredag.")]
        {
            assert!(!WakeWord::new(name).in_wake_word(heard), "{name}: {heard}");
            assert!(!WakeWord::new(name).stop_with_name(&format!("{heard} Stop.")), "{name}: {heard}");
        }
    }

    /// Whether a phrase holds the name, word by word as the engine checks a transcript.
    fn wakes(wake: &WakeWord, phrase: &str) -> bool {
        phrase.split_whitespace().any(|w| wake.matches(&normalize(w)))
    }

    fn strip_wake(text: &str) -> Option<String> {
        WakeWord::new("Freya").strip(text)
    }

    #[test]
    fn wakes_on_freya_alone_or_after_a_greeting() {
        let freya = WakeWord::new("Freya");
        for phrase in ["Freya,", "freya", "hey Freja", "hei Freia", "Frøya.", "okay Freyja", "hi Freya", "hei, Freya"]
        {
            assert!(wakes(&freya, phrase), "{phrase}");
        }
        for phrase in ["free", "Frey", "hey there", "fresh", "Eden"] {
            assert!(!wakes(&freya, phrase), "{phrase}");
        }
    }

    #[test]
    fn strips_the_wake_word_from_a_transcript() {
        assert_eq!(strip_wake("Freya, hvordan blir været i Oslo?").as_deref(), Some("hvordan blir været i Oslo?"));
        assert_eq!(strip_wake("Hei Freia. Hva er klokka?").as_deref(), Some("Hva er klokka?"));
        assert_eq!(strip_wake("Freya.").as_deref(), Some(""));
        assert_eq!(strip_wake("We sailed past Frøya yesterday"), None);
        assert_eq!(strip_wake("Hey, from. Hey, Freya! Tell me a joke.").as_deref(), Some("Tell me a joke."));
        assert_eq!(strip_wake("I told my sister Freya about it"), None);
        assert_eq!(strip_wake("Hi Freya, what's the weather?").as_deref(), Some("what's the weather?"));
        assert_eq!(strip_wake("Hei, Freya. Hvordan er været?").as_deref(), Some("Hvordan er været?"));
        assert_eq!(strip_wake("Hei hei Freja, hvordan er været?").as_deref(), Some("hvordan er været?"));
        assert_eq!(strip_wake("God morgen Freya, hvordan er været?").as_deref(), Some("hvordan er været?"));
        assert_eq!(strip_wake("Good morning, Freya.").as_deref(), Some("Good morning"));
        assert_eq!(strip_wake("Good night Freya").as_deref(), Some("Good night"));
        assert_eq!(strip_wake("Hey Freya.").as_deref(), Some(""));
        let freya = WakeWord::new("Freya");
        assert_eq!(freya.drop_trailing("What time is it now, please, Freya?"), "What time is it now, please?");
        assert_eq!(freya.drop_trailing("Turn off the lights Freya"), "Turn off the lights");
        assert_eq!(freya.drop_trailing("Freya"), "Freya");
        assert_eq!(freya.drop_trailing("Tell me a joke"), "Tell me a joke");
        // After a preposition it is a place, unless a comma sets the name apart.
        assert_eq!(freya.drop_trailing("Hva er været på Frøya"), "Hva er været på Frøya");
        assert_eq!(freya.drop_trailing("What's the weather in Oslo, Freya"), "What's the weather in Oslo");
        assert_eq!(freya.drop_trailing("Hva er været på, Freya"), "Hva er været på");
        assert_eq!(strip_wake("Heifreya, hvordan er været?").as_deref(), Some("hvordan er været?"));
        assert_eq!(strip_wake("Hi."), None);
    }

    #[test]
    fn homie_is_the_default_name() {
        let homie = WakeWord::default();
        assert_eq!(homie.name(), "Homie");
        assert_eq!(homie.strip("Homie, turn off the lights.").as_deref(), Some("turn off the lights."));
        assert_eq!(homie.strip("Hey homey, tell me a joke").as_deref(), Some("tell me a joke"));
        assert_eq!(homie.strip("Heyhomie what's the weather").as_deref(), Some("what's the weather"));
        assert_eq!(homie.strip("Home, turn off the lights."), None);
        assert_eq!(homie.strip("Freya, tell me a joke"), None);
        assert!(wakes(&homie, "hey Homie"));
    }

    #[test]
    fn any_name_works_without_a_spelling_table() {
        let zelda = WakeWord::new("Zelda");
        assert_eq!(zelda.strip("Zelda, tell me a joke.").as_deref(), Some("tell me a joke."));
        assert_eq!(zelda.strip("Homie, tell me a joke."), None);
    }
}
