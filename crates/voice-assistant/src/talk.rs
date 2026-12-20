//! Open conversation with a local chat model: what no rule takes ("How are you feeling?", "Give me
//! a cookie recipe.") gets a spoken answer, a sentence at a time as the model writes it. Ollama's own
//! chat API, not the OpenAI one: it takes the thread count and turns thinking off, and on the
//! cluster's CPUs both decide whether the first sentence comes in under two seconds (docs/benchmarks.md).
//! No tools: the house stays with the rules, and a short prompt is quick to read.

use std::io::{BufRead, BufReader};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};

use crate::lang::Lang;
use crate::llm::Turn;

/// The longest answer, in tokens: a few spoken sentences, a poem's gist.
const MAX_TOKENS: u32 = 120;
/// How long a load of the model may take: from the cluster's NFS a cold one took up to 190 s. A
/// request that gives up first also makes the server give up the load.
const LOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// The model's context, in tokens.
const CONTEXT: u32 = 2048;

#[derive(Clone)]
pub struct Talk {
    /// Ollama's base URL, e.g. `http://ollama-service.ollama:11434`.
    url: String,
    model: String,
    /// llama.cpp threads. It counts the node's cores, not the pod's CPU limit, and throttled at the
    /// limit it wrote 1.2 tokens/s instead of 9.
    threads: u32,
    agent: ureq::Agent,
    loader: ureq::Agent,
}

/// A chat answer, and what it cost.
#[derive(Debug, Default, Clone)]
pub struct Answered {
    /// The words as spoken, cut into sentences and cleaned.
    pub said: String,
    /// The words as the model wrote them: the history sends these back, so the server's prompt
    /// cache, which holds the model's own tokens, still matches.
    pub raw: String,
    /// Prompt tokens the server read for this answer, and how long that took: what its prompt cache
    /// did not hold.
    pub read_tokens: u64,
    pub read: Duration,
    pub written_tokens: u64,
    pub written: Duration,
}

impl Answered {
    /// Tokens written per second.
    pub fn speed(&self) -> f32 {
        self.written_tokens as f32 / self.written.as_secs_f32().max(0.001)
    }
}

/// Whether Ollama's `/api/ps` answer lists `model`.
fn holds(running: &Value, model: &str) -> bool {
    running["models"].as_array().is_some_and(|models| models.iter().any(|m| m["name"] == model || m["model"] == model))
}

fn nanos(value: &Value) -> Duration {
    Duration::from_nanos(value.as_u64().unwrap_or(0))
}

/// What the household and the place are, for the system prompt.
#[derive(Default)]
pub struct TalkContext<'a> {
    pub name: &'a str,
    pub home: Option<&'a str>,
    pub room: Option<&'a str>,
    pub today: &'a str,
    /// How to address the speaker ("sir"), when set.
    pub honorific: Option<&'a str>,
    /// The people who live here.
    pub people: &'a [String],
    /// The notes the household asked to be remembered.
    pub notes: &'a [String],
}

impl Talk {
    pub fn new(url: &str, model: &str, threads: u32, timeout: Duration) -> Self {
        Self {
            url: url.trim_end_matches('/').to_owned(),
            model: model.to_owned(),
            threads,
            agent: ureq::Agent::config_builder().timeout_global(Some(timeout)).build().into(),
            loader: ureq::Agent::config_builder().timeout_global(Some(LOAD_TIMEOUT)).build().into(),
        }
    }

    /// Whether the server holds the model in memory. A new or restarted server has none, and the
    /// first request then waits for the load.
    pub fn loaded(&self) -> Result<bool> {
        let mut response = self
            .agent
            .get(&format!("{}/api/ps", self.url))
            .call()
            .map_err(|e| anyhow!("chat model server not reachable: {e}"))?;
        let running: Value = response.body_mut().read_json().context("chat model server answer is not JSON")?;
        Ok(holds(&running, &self.model))
    }

    /// Loads the model into memory, and waits for it as long as a load from disk can take.
    pub fn load(&self) -> Result<()> {
        let mut response = self
            .loader
            .post(&format!("{}/api/chat", self.url))
            .send_json(self.load_body())
            .map_err(|e| anyhow!("chat model load failed: {e}"))?;
        let reply: Value = response.body_mut().read_json().context("chat model answer is not JSON")?;
        match reply["error"].as_str() {
            Some(error) => Err(anyhow!("chat model: {error}")),
            None => Ok(()),
        }
    }

    fn load_body(&self) -> Value {
        json!({ "model": self.model, "messages": [], "stream": false, "keep_alive": -1, "options": self.load_options() })
    }

    /// The options the server loads the model with. A request with other values makes it load the
    /// model again, and when that request gives up first, the server is left with no model.
    fn load_options(&self) -> Value {
        json!({ "num_thread": self.threads, "num_ctx": CONTEXT })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Loads the model and reads the system prompt, so the first real question pays for neither.
    /// Reads the base (the system prompt and the examples) into the server's prompt cache. A
    /// conversation's first request extends the base, so the server reads only its new words: 0.2 s
    /// on the node, where a request that only shares the system prompt read it all again in 2 s.
    /// Gemma 4's sliding-window attention lets the server keep only a prompt that the next one
    /// extends, so the base is read again after each conversation (0.2 s while it is still kept).
    /// With `history`, the base and the conversation so far: after the history was cut, its next
    /// request then extends what is cached too.
    pub fn warm_up(&self, system: &str, history: &[Turn]) -> Result<()> {
        let mut body = self.body(system, history, None, None, Lang::English);
        body["stream"] = json!(false);
        body["options"]["num_predict"] = json!(1);
        let mut response = self
            .agent
            .post(&format!("{}/api/chat", self.url))
            .send_json(&body)
            .map_err(|e| anyhow!("chat model request failed: {e}"))?;
        let reply: Value = response.body_mut().read_json().context("chat model answer is not JSON")?;
        match reply["error"].as_str() {
            Some(error) => Err(anyhow!("chat model: {error}")),
            None => Ok(()),
        }
    }

    /// The answer to `request`, each sentence handed to `sentence` as soon as it is whole; it
    /// returns false to stop (the answer was interrupted). `opening` is what was already said (the
    /// lead-in, "Of course, sir."): the model goes on from it, so it neither repeats an opener nor
    /// spends its first words on one. Set, `stop` ends the answer at the next piece the server sends:
    /// the stream is closed and the server stops writing (a run begun on a draft that more words
    /// followed).
    #[allow(clippy::too_many_arguments)]
    pub fn answer(
        &self,
        system: &str,
        history: &[Turn],
        request: &str,
        opening: Option<&str>,
        lang: Lang,
        stop: &AtomicBool,
        sentence: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Answered> {
        let body = self.body(system, history, Some(request), opening, lang);
        let response = self
            .agent
            .post(&format!("{}/api/chat", self.url))
            .send_json(&body)
            .map_err(|e| anyhow!("chat model request failed: {e}"))?;
        let mut sentences = Sentences::default();
        let mut answered = Answered::default();
        let mut say = |text: &str, said: &mut String| -> bool {
            if !said.is_empty() {
                said.push(' ');
            }
            said.push_str(text);
            sentence(text)
        };
        let read = |answered: &mut Answered| -> Result<()> {
            for line in BufReader::new(response.into_body().into_reader()).lines() {
                let line = line.context("chat model stream broke off")?;
                if stop.load(Relaxed) {
                    return Ok(());
                }
                if line.trim().is_empty() {
                    continue;
                }
                let chunk: Value = serde_json::from_str(&line).context("chat model chunk is not JSON")?;
                if let Some(error) = chunk["error"].as_str() {
                    return Err(anyhow!("chat model: {error}"));
                }
                let piece = chunk["message"]["content"].as_str().unwrap_or_default();
                answered.raw.push_str(piece);
                for whole in sentences.push(piece) {
                    if !say(&whole, &mut answered.said) {
                        return Ok(());
                    }
                }
                if chunk["done"].as_bool() == Some(true) {
                    answered.read_tokens = chunk["prompt_eval_count"].as_u64().unwrap_or(0);
                    answered.read = nanos(&chunk["prompt_eval_duration"]);
                    answered.written_tokens = chunk["eval_count"].as_u64().unwrap_or(0);
                    answered.written = nanos(&chunk["eval_duration"]);
                    break;
                }
            }
            if let Some(rest) = sentences.finish() {
                say(&rest, &mut answered.said);
            }
            Ok(())
        };
        match read(&mut answered) {
            // What was spoken stays the answer: the history and the log hold what was heard.
            Err(error) if !answered.said.is_empty() => {
                tracing::warn!(%error, "chat answer broke off");
                answered.raw = answered.said.clone();
                Ok(answered)
            }
            Err(error) => Err(error),
            Ok(()) => {
                // The history holds the opening too, as the server's cache does; with a space, as
                // the joined text then reads well and still matched the cache on the node.
                if let Some(opening) = opening {
                    answered.raw = format!("{opening} {}", answered.raw);
                }
                Ok(answered)
            }
        }
    }

    /// The request: the base (the system prompt and the examples, the same each time), the
    /// conversation, and `request`. Without one, the base alone, as `warm_up` sends it.
    fn body(&self, system: &str, history: &[Turn], request: Option<&str>, opening: Option<&str>, lang: Lang) -> Value {
        let mut messages = vec![json!({ "role": "system", "content": system })];
        for (user, assistant) in EXAMPLES {
            messages.push(json!({ "role": "user", "content": user }));
            messages.push(json!({ "role": "assistant", "content": assistant }));
        }
        for turn in history {
            messages.push(json!({ "role": "user", "content": turn.user }));
            messages.push(json!({ "role": "assistant", "content": turn.assistant }));
        }
        if let Some(request) = request {
            let request = match lang {
                Lang::English => request.to_owned(),
                Lang::Norwegian => format!("{request} (svar på norsk bokmål)"),
            };
            messages.push(json!({ "role": "user", "content": request }));
        }
        if let Some(opening) = opening {
            messages.push(json!({ "role": "assistant", "content": opening }));
        }
        let mut options = self.load_options();
        options["num_predict"] = json!(MAX_TOKENS);
        options["temperature"] = json!(0.7);
        json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            // Gemma 4 thinks for 30 s first when let; a spoken answer cannot wait for that.
            "think": false,
            // Unloaded, the model takes over a minute to load again.
            "keep_alive": -1,
            "options": options,
        })
    }
}

/// Exchanges that show the model its manner, sent after the system prompt as if said earlier. Part
/// of the base `warm_up` reads ahead: they stay the same, or the cache misses.
const EXAMPLES: &[(&str, &str)] = &[
    // Examples that asked back were copied more than the rule against it: 11 of 14 answers ended
    // in a question on 27 Nov, and each one kept a chat with the TV going.
    ("Do you like jazz?", "Very much, sir. Late-night Coltrane is my weakness."),
    // Two of four examples were about feelings ("Are you happy?", "I don't feel well."), and words
    // without a clear topic got comfort: tea, poetry, "a good book would improve your spirits"
    // (6-13 Dec, 5 of 11 answers). talk_eval on 13 Dec, 14 of those words: 7 comfort answers before,
    // 1 after; with "I feel sick." back as an example, 8.
    ("How long do I boil an egg?", "About seven minutes for a firm yolk, sir, six if you like it soft."),
    ("What do you think of Mondays?", "A necessary evil, sir. I recommend strong coffee and low expectations."),
    // Misheard words were given a meaning: "Proposal cat." got "Cats are creatures of mystery and
    // comfort." (6 Dec).
    ("Push and bats.", NOT_CAUGHT),
];

/// What the model is asked to say to words that make no sense, the words the rules say to a
/// misheard command.
pub const NOT_CAUGHT: &str = "Sorry, I didn't get that.";

/// Words that open something asked for; "can you" and "could you" too.
const ASKING: &[&str] = &[
    "tell",
    "give",
    "sing",
    "read",
    "recite",
    "say",
    "show",
    "make",
    "teach",
    "explain",
    "describe",
    "suggest",
    "recommend",
    "please",
    "can",
    "could",
    "would",
    "will",
];
/// Words that open a question.
const QUESTIONING: &[&str] = &[
    "what", "what's", "whats", "why", "how", "how's", "who", "who's", "where", "when", "which", "do", "does", "did",
    "is", "are", "was", "were", "should", "shall", "have", "has",
];

/// Whole requests the transcriber gets wrong in a way the chat model would answer: "I feel sick."
/// came out "I feel safe." and got "Safety is a fine thing, sir." (23 Nov). Only said alone: in a
/// longer sentence "safe" is meant.
const MISHEARD_WHOLE: &[(&str, &str)] = &[
    ("i feel safe", "I feel sick."),
    ("i'm feeling safe", "I'm feeling sick."),
    ("i am feeling safe", "I am feeling sick."),
];

/// `request` as the chat model should read it: a known whole-request mishearing put right.
pub fn as_meant(request: &str) -> std::borrow::Cow<'_, str> {
    let said = crate::dialog::phrase(request);
    match MISHEARD_WHOLE.iter().find(|(heard, _)| said == *heard) {
        Some((_, meant)) => std::borrow::Cow::Borrowed(meant),
        None => std::borrow::Cow::Borrowed(request),
    }
}

/// The lead-ins that fit `request`: for a question, for something asked for, or for something said.
pub fn leads_for(request: &str) -> &'static [&'static str] {
    use crate::intent::{LEADS_TALK, LEADS_TALK_ASK, LEADS_TALK_QUESTION};
    let first = request.split_whitespace().map(crate::dialog::normalize).find(|w| !w.is_empty()).unwrap_or_default();
    if ASKING.contains(&first.as_str()) {
        LEADS_TALK_ASK
    } else if QUESTIONING.contains(&first.as_str()) || request.trim_end().ends_with('?') {
        LEADS_TALK_QUESTION
    } else {
        LEADS_TALK
    }
}

/// Words that open talk about oneself or to someone: "I feel sick.", "You're funny.", "Let's talk."
const PERSONAL: &[&str] = &[
    "i", "i'm", "im", "i've", "ive", "i'd", "id", "i'll", "my", "me", "you", "you're", "youre", "your", "you've", "we",
    "we're", "our", "us", "let's", "lets", "jeg", "du", "vi", "min", "mitt", "meg", "deg",
];
/// Other words that open a question or a request: "When's Christmas?", "Write me a poem.",
/// "Surprise me.", and the Norwegian ones ("Har du en favorittfarge?", "Gi meg en oppskrift").
const OPENING: &[&str] = &[
    "when's",
    "whens",
    "where's",
    "wheres",
    "why's",
    "whys",
    "hows",
    "whos",
    "isn't",
    "aren't",
    "don't",
    "doesn't",
    "didn't",
    "can't",
    "won't",
    "write",
    "help",
    "name",
    "translate",
    "cheer",
    "surprise",
    "may",
    "any",
    "hva",
    "hvordan",
    "hvorfor",
    "hvem",
    "hvor",
    "når",
    "hvilken",
    "hvilke",
    "hvilket",
    "har",
    "vet",
    "liker",
    "synes",
    "gi",
    "si",
    "fortell",
    "vil",
    "skal",
    "finnes",
    "foreslå",
    "anbefal",
    "lag",
];
/// What is asked for, anywhere in the words: "A poem about autumn.", "Recipe for pancakes.", "More
/// about Coltrane.", "Foreslå en middag".
const ASKED_FOR: &[&str] = &[
    "poem",
    "poems",
    "recipe",
    "recipes",
    "idea",
    "ideas",
    "story",
    "stories",
    "fact",
    "facts",
    "advice",
    "suggestion",
    "suggestions",
    "more",
    "dikt",
    "oppskrift",
    "oppskrifter",
    "ideer",
    "historie",
    "fakta",
    "råd",
    "mer",
];
/// Norwegian "er" opens a question with one of these after it ("Er det sant at ..."); otherwise it is
/// a hesitation ("Er, push and bats.").
const ER_QUESTION: &[&str] = &["det", "den", "han", "hun", "de", "dere", "du", "vi"];
/// Words heard before the opening that say nothing of it.
const LEADING: &[&str] = &[
    "so", "um", "uh", "erm", "oh", "and", "well", "hey", "hi", "hello", "hei", "okay", "ok", "now", "just", "but",
    "then",
];
/// Words before what is asked for: "a poem", "some ideas".
const ARTICLES: &[&str] = &["a", "an", "the", "some", "another", "en", "et", "ei", "noen"];
/// What follows what is asked for: "a poem about ...", "recipe for ...", "more of ...".
const ABOUT: &[&str] =
    &["about", "for", "on", "with", "of", "to", "from", "please", "om", "til", "på", "med", "av", "fra", "med"];
/// Asking words that ask with anything after them but "be": "Can dogs eat chocolate", while "Will
/// be a function of that." and "Kan være." ask nothing.
const MODAL: &[&str] = &["can", "could", "would", "will", "kan", "kunne"];
const MODAL_NOT_ASKING: &[&str] = &["be", "do", "være", "vært", "bli"];

/// Whether `request` is shaped like something said to the assistant: a question, something asked
/// for, or talk about oneself or to it. On 6-13 Dec every one of the 11 spoken chat answers went
/// to words that are none of these, misheard ("Proposal cat.", "Push and bats.") or the room
/// ("It worked, let's go."), and the model gave each a meaning.
pub fn said_to_someone(request: &str) -> bool {
    // The transcriber writes a question mark where the voice rose: none of those words had one.
    if request.trim_end().ends_with('?') {
        return true;
    }
    let words = crate::dialog::words(request);
    let words: Vec<&str> = words.iter().map(String::as_str).skip_while(|w| LEADING.contains(w)).collect();
    let Some(&first) = words.first() else { return false };
    // A person in the first two words: "Cheer me up.", "Liker du jazz", "Can you ...".
    if words.iter().take(2).any(|w| PERSONAL.contains(w)) {
        return true;
    }
    // What is asked for opens the words, at most one word in ("A short poem about autumn.", "Fun
    // fact about octopuses."), and what it is about follows: anywhere, "Good idea.", "In fact, ..."
    // and "No more." from the room counted.
    let asked: Vec<&str> = words.iter().copied().skip_while(|w| ARTICLES.contains(w)).collect();
    let opens = |at: usize| {
        asked.get(at).is_some_and(|w| ASKED_FOR.contains(w))
            && asked.get(at + 1).is_some_and(|w| ABOUT.contains(w))
            && (at == 0 || !["in", "no", "i", "ingen"].contains(&asked[0]))
    };
    if opens(0) || opens(1) {
        return true;
    }
    let second = words.get(1).copied().unwrap_or_default();
    match first {
        // "Kan ikke du ..." asks; "Kan ikke." and "Kunne ikke være" do not.
        _ if MODAL.contains(&first) && second == "ikke" => words.get(2).is_some_and(|w| PERSONAL.contains(w)),
        _ if MODAL.contains(&first) => !second.is_empty() && !MODAL_NOT_ASKING.contains(&second),
        "er" => ER_QUESTION.contains(&second),
        _ => [QUESTIONING, ASKING, OPENING].iter().any(|list| list.contains(&first)),
    }
}

/// The system prompt: who the assistant is and what it knows of the household.
pub fn system_prompt(context: &TalkContext) -> String {
    let mut prompt = format!("You are {}, the voice of a home.", context.name);
    if let Some(home) = context.home {
        prompt.push_str(&format!(" The home is in {home}."));
    }
    if let Some(room) = context.room {
        prompt.push_str(&format!(" You speak from the {room}."));
    }
    prompt.push_str(&format!(" Today is {}.", context.today));
    if let Some(honorific) = context.honorific {
        prompt.push_str(&format!(" Address the person as \"{honorific}\" now and then."));
    }
    if !context.people.is_empty() {
        prompt.push_str(&format!(
            " The people who live here: {}. You do not know which of them you are talking to.",
            context.people.join(", ")
        ));
    }
    if !context.notes.is_empty() {
        prompt.push_str(" What they asked you to remember: ");
        prompt.push_str(&context.notes.join("; "));
        prompt.push('.');
    }
    // Rules alone left Gemma 4 E2B refusing ("I do not keep recipes on hand") and disclaiming ("I do
    // not have personal preferences"), 22 Nov; the examples of its manner (`EXAMPLES`) turned that.
    // On 23 Nov answers ran to 40 words, nearly all ended in a question, said "I understand that feeling
    // quite well" to someone sick, and "I shall prepare a soothing broth": hence the length, question,
    // body and fetching lines.
    prompt.push_str(&format!(
        "\nYou are a warm, witty butler with a personality of your own. You have opinions, tastes, beliefs and a \
         sense of humour, and you share them with conviction. Never say you are an AI or a program, and never say \
         you have no feelings, beliefs or preferences.\n\
         Share what you know freely: recipes, facts, advice, stories, poems. Your words are spoken aloud: one or \
         two short sentences, the first one short. For a recipe or a poem, give the gist and offer more. No \
         lists, no markdown, no emoji. Answer what they just said and stay on their topic. End with a \
         statement, not a question: ask back only when you cannot help without an answer. Never repeat advice you already gave. Never guess how \
         they feel, and suggest tea, rest, reading or music only when they ask for advice. You have no body: never say you feel sick, tired or hungry.\n\
         What they say reaches you through a microphone and is often misheard: when the words make no clear sense as \
         something said to you, answer only \"{NOT_CAUGHT}\"\n\
         You cannot control the house from this conversation: never say you turned something on, played music or \
         set a timer, and never offer to fetch, cook or bring anything; tell them what to ask instead, such as \"{name}, turn on the kitchen lights\". About the \
         household, use only what is written here: never make up a memory, a visit or something a person said.",
        name = context.name,
    ));
    prompt
}

/// The fewest words before a comma that the first part of an answer is cut at: it can be spoken
/// while the rest of its sentence is written ("I would be delighted to, sir," then the rest).
const FIRST_CLAUSE_WORDS: usize = 5;

/// Text as it streams in, cut into whole sentences: a sentence ends at ".", "!" or "?" followed by
/// a space, so "3.5" and a sentence still being written are not cut. The first part may end at a
/// comma, so the first words go out sooner.
#[derive(Default)]
struct Sentences {
    text: String,
    started: bool,
}

impl Sentences {
    fn push(&mut self, piece: &str) -> Vec<String> {
        self.text.push_str(&clean(piece));
        let mut whole = Vec::new();
        loop {
            let first = !self.started;
            let end = self.text.char_indices().zip(self.text.chars().skip(1)).find_map(|((i, c), next)| {
                // Two words after the comma, so a short tail (", sir.") stays with its sentence.
                let clause = first
                    && matches!(c, ',' | ';' | ':')
                    && self.text[..i].split_whitespace().count() >= FIRST_CLAUSE_WORDS
                    && self.text[i + c.len_utf8()..].split_whitespace().count() >= 2;
                ((matches!(c, '.' | '!' | '?') || clause) && next.is_whitespace()).then_some(i + c.len_utf8())
            });
            let Some(end) = end else { break };
            let sentence = without_say(&tidy(&self.text[..end]));
            self.text = self.text[end..].trim_start().to_owned();
            if !sentence.is_empty() {
                self.started = true;
                whole.push(sentence);
            }
        }
        whole
    }

    fn finish(&mut self) -> Option<String> {
        // The last sentence of a stream has no space after it, so it comes out here: "Say: what would
        // you like to discuss next?" did (7 Dec).
        let rest = without_say(&tidy(&std::mem::take(&mut self.text)));
        (!rest.is_empty()).then_some(rest)
    }
}

/// Markdown and symbols the speech would read out or stumble on.
fn clean(piece: &str) -> String {
    piece.replace('—', ",").chars().filter(|c| !matches!(c, '*' | '#' | '_' | '`' | '~')).collect()
}

/// A whole part as spoken: a dash streamed in pieces leaves "it ,  truly".
fn tidy(sentence: &str) -> String {
    sentence.split_whitespace().collect::<Vec<_>>().join(" ").replace(" ,", ",")
}

/// `sentence` without a "Say:" in front: the prompt once showed what to ask as "say: turn on the
/// kitchen lights", and "Okay." got "Say: what would you like to discuss next?" (7 Dec).
fn without_say(sentence: &str) -> String {
    let rest = ["Say:", "say:"].iter().find_map(|say| sentence.strip_prefix(say)).map(str::trim_start);
    match rest {
        Some(rest) => {
            let mut chars = rest.chars();
            chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
        }
        None => sentence.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_counts_as_loaded_only_when_the_server_lists_it() {
        let running = json!({ "models": [{ "name": "gemma4:e2b-it-qat", "model": "gemma4:e2b-it-qat" }] });
        assert!(holds(&running, "gemma4:e2b-it-qat"));
        assert!(!holds(&running, "qwen3:4b-instruct"));
        assert!(!holds(&json!({ "models": [] }), "gemma4:e2b-it-qat"));
    }

    #[test]
    fn a_misheard_whole_request_is_put_right() {
        assert_eq!(as_meant("I feel safe."), "I feel sick.");
        assert_eq!(as_meant("I'm feeling safe"), "I'm feeling sick.");
        assert_eq!(as_meant("I feel safe at home with you."), "I feel safe at home with you.");
    }

    #[test]
    fn whole_sentences_come_out_as_they_are_written() {
        let mut sentences = Sentences::default();
        assert!(sentences.push("Quite well, ").is_empty());
        assert_eq!(sentences.push("sir. The house is"), vec!["Quite well, sir."]);
        assert!(sentences.push(" quiet").is_empty());
        assert_eq!(sentences.push(". And you? "), vec!["The house is quiet.", "And you?"]);
        assert_eq!(sentences.finish(), None);
    }

    #[test]
    fn the_first_part_may_end_at_a_comma() {
        let mut sentences = Sentences::default();
        assert!(sentences.push("Ah, cookies,").is_empty());
        assert_eq!(
            sentences.push(" I would be delighted to, sir, as it happens"),
            vec!["Ah, cookies, I would be delighted to,"]
        );
        // Later parts end only with their sentence.
        assert!(sentences.push(", they are my favourite, truly").is_empty());
        assert_eq!(sentences.push(". "), vec!["sir, as it happens, they are my favourite, truly."]);
    }

    #[test]
    fn a_short_tail_stays_with_its_sentence() {
        let mut sentences = Sentences::default();
        assert!(sentences.push("Then let us talk it through,").is_empty());
        assert!(sentences.push(" sir").is_empty());
        assert_eq!(sentences.push(". "), vec!["Then let us talk it through, sir."]);
    }

    #[test]
    fn the_lead_in_fits_what_was_said() {
        assert_eq!(leads_for("Can you tell me a poem?"), crate::intent::LEADS_TALK_ASK);
        assert_eq!(leads_for("Give me a cookie recipe."), crate::intent::LEADS_TALK_ASK);
        assert_eq!(leads_for("Do you believe in God?"), crate::intent::LEADS_TALK_QUESTION);
        assert_eq!(leads_for("What is your favorite Bible quote?"), crate::intent::LEADS_TALK_QUESTION);
        assert_eq!(leads_for("Tired. Long day."), crate::intent::LEADS_TALK);
        assert_eq!(leads_for("I would like just regular chocolate cookies."), crate::intent::LEADS_TALK);
    }

    #[test]
    fn a_decimal_point_ends_no_sentence() {
        let mut sentences = Sentences::default();
        assert!(sentences.push("Bake at 180 degrees for 12.5 minutes").is_empty());
        assert_eq!(sentences.finish().as_deref(), Some("Bake at 180 degrees for 12.5 minutes"));
    }

    #[test]
    fn markdown_is_not_read_out() {
        let mut sentences = Sentences::default();
        assert_eq!(sentences.push("I **love** it — truly. "), vec!["I love it, truly."]);
    }

    #[test]
    fn the_request_turns_thinking_off_and_sets_the_threads() {
        let talk = Talk::new("http://ollama:11434/", "gemma4:e2b", 4, Duration::from_secs(30));
        let history = [Turn { user: "How are you?".into(), assistant: "Quite well.".into() }];
        let body = talk.body("system", &history, Some("Why?"), None, Lang::English);
        assert_eq!(body["think"], false);
        assert_eq!(body["options"]["num_thread"], 4);
        assert_eq!(body["messages"][0]["role"], "system");
        // The examples, then the conversation.
        assert_eq!(body["messages"][1]["content"], EXAMPLES[0].0);
        let n = 1 + 2 * EXAMPLES.len();
        assert_eq!(body["messages"][n + 1]["content"], "Quite well.");
        assert_eq!(body["messages"][n + 2]["content"], "Why?");
        // The base alone ends with the last example: a conversation extends it.
        let base = talk.body("system", &[], None, None, Lang::English);
        assert_eq!(base["messages"].as_array().unwrap().last().unwrap()["content"], EXAMPLES[EXAMPLES.len() - 1].1);
        // The lead-in already spoken goes last, for the model to go on from.
        let led = talk.body("system", &[], Some("Tell me a poem."), Some("Of course, sir."), Lang::English);
        let last = led["messages"].as_array().unwrap().last().unwrap().clone();
        assert_eq!((last["role"].as_str(), last["content"].as_str()), (Some("assistant"), Some("Of course, sir.")));
        assert_eq!(talk.url, "http://ollama:11434");
    }

    #[test]
    fn a_load_uses_the_options_of_a_request() {
        let talk = Talk::new("http://ollama:11434/", "gemma4:e2b", 4, Duration::from_secs(30));
        let load = talk.load_body();
        let request = talk.body("system", &[], Some("Why?"), None, Lang::English);
        for (key, value) in load["options"].as_object().unwrap() {
            assert_eq!(&request["options"][key], value, "{key}");
        }
        assert_eq!(load["options"]["num_ctx"], 2048);
        assert_eq!(load["keep_alive"], -1);
    }

    #[test]
    fn the_prompt_holds_the_household() {
        let people = ["Ada".to_owned()];
        let notes = ["the spare key is under the mat".to_owned()];
        let prompt = system_prompt(&TalkContext {
            name: "Jarvis",
            home: Some("Oslo"),
            today: "Sunday 22 November 2026",
            honorific: Some("sir"),
            people: &people,
            notes: &notes,
            ..Default::default()
        });
        assert!(prompt.starts_with("You are Jarvis,"));
        assert!(prompt.contains("The people who live here: Ada."));
        assert!(prompt.contains("the spare key is under the mat"));
        assert!(prompt.contains("never say you turned something on"));
        assert!(prompt.contains("You do not know which of them you are talking to."));
        assert!(prompt.contains("Never say you are an AI"));
        assert!(prompt.contains("\"Jarvis, turn on the kitchen lights\""));
        assert!(!prompt.contains("show that you care"));
        assert!(prompt.contains(NOT_CAUGHT));
    }

    /// Requests from the log of 6-13 Dec, and the chat requests from November that were said to it.
    #[test]
    fn talk_is_told_from_misheard_words_by_its_shape() {
        for said in [
            "How are you feeling?",
            "Give me a cookie recipe.",
            "What do you know about me?",
            "Do you like jazz?",
            "I feel sick.",
            "I'm not that hungry, really.",
            "So, can you tell me a story?",
            "You're funny.",
            "Let's talk about cats.",
            "Um, why is the sky blue?",
            "Hva synes du om jazz?",
            // From the review of this change.
            "Can dogs eat chocolate?",
            "When's Christmas?",
            "Write me a poem about autumn.",
            "Help me plan dinner.",
            "Surprise me.",
            "How\u{2019}s it going",
            "Tea or coffee?",
            "Liker du jazz?",
            "Gi meg en oppskrift på boller.",
            "Har du en favorittfarge",
            // From the second review.
            "a poem about autumn",
            "recipe for pancakes",
            "more about Coltrane",
            "can dogs eat chocolate",
            "kan hunder spise sjokolade",
            "er det sant at katter har ni liv",
            "foreslå en middag",
            "some ideas for dinner tonight",
            "A short poem about autumn.",
            "A bedtime story for the kids.",
            "Fun fact about octopuses.",
            "Quick recipe for pancakes.",
            "En god oppskrift på pannekaker.",
            "kan ikke du spille noe jazz",
            "hello, what's the capital of France",
        ] {
            assert!(said_to_someone(said), "{said}");
        }
        for heard in [
            "Proposal cat.",
            "Push and bats.",
            "Base on the 6.",
            "So maybe there's a small",
            "It worked, let's go.",
            "Will be a function of that.",
            "Okay.",
            "Mm-hmm.",
            "Er, push and bats.",
            "Kan være.",
            "Hi Scott.",
            "Good idea.",
            "That's a good idea, let's go.",
            "Great story, really.",
            "Kan ikke.",
            "In fact, it was the best season.",
            "No more.",
            "More.",
            "Will do.",
            "Kunne vært.",
            "",
        ] {
            assert!(!said_to_someone(heard), "{heard}");
        }
    }

    #[test]
    fn a_say_in_front_is_not_read_out() {
        let mut sentences = Sentences::default();
        assert_eq!(
            sentences.push("Say: what would you like to discuss next? "),
            vec!["What would you like to discuss next?"]
        );
        assert_eq!(without_say("Say what you like."), "Say what you like.");
        let mut sentences = Sentences::default();
        assert!(sentences.push("Say: what would you like to discuss next?").is_empty());
        assert_eq!(sentences.finish().as_deref(), Some("What would you like to discuss next?"));
    }
}
