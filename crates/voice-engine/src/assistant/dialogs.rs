//! Multi-turn dialogs through a real [`Worker`]: a question the assistant asks back ("Which room?",
//! "For how long?", "Arm the alarm?") and the reply that answers it, as the listener hears them.
//!
//! [`Worker::for_test`] builds a worker with no network service but an optional [`FakeHa`]: no
//! speech, no language model, no weather or departures. [`Dialog::say`] passes a text to
//! `Worker::heard` as the listener's transcript and returns the answer the worker spoke.
//!
//! The tests state what the worker does now. A known bug has its test written for the right
//! behaviour and `#[ignore]`d with the reason, until the fix lands.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Mutex;

use serde_json::{json, Value};

use super::conversation::{CHOICE_WINDOW, CONFIRM_WINDOW, HISTORY_MAX_AGE, RETRY_WINDOW, ROOM_WINDOW};
use super::*;

/// Speech output that says nothing: the dialog is read from the answer events.
struct Silent;

impl Tts for Silent {
    fn speak(&mut self, _: &str, _: Lang, _: &mut dyn FnMut(&[i16])) -> anyhow::Result<()> {
        Ok(())
    }
}

/// A listener that hears nothing: the tests hand the worker its transcripts.
struct Deaf;

impl Transcribe for Deaf {
    fn transcribe(&mut self, _: &[i16]) -> anyhow::Result<Vec<Transcript>> {
        Ok(Vec::new())
    }
}

/// A listener that hears the same text in everything.
struct Hears(&'static str);

impl Transcribe for Hears {
    fn transcribe(&mut self, _: &[i16]) -> anyhow::Result<Vec<Transcript>> {
        Ok(vec![Transcript { lang: Lang::English, text: self.0.to_owned(), score: 0.0 }])
    }
}

/// What the fake Home Assistant has, and the service calls made to it.
#[derive(Default)]
struct House {
    lights: Value,
    scenes: Value,
    /// The shopping list's items, as `todo.get_items` returns them.
    items: Vec<Value>,
    calls: Vec<String>,
}

/// Home Assistant on a local port: the templates the worker renders for lights, scenes and to-do
/// lists, and service calls, which are recorded. Other templates render as an empty list.
pub(super) struct FakeHa {
    url: String,
    house: Arc<Mutex<House>>,
}

impl FakeHa {
    /// A kitchen and a living room, each with a light and a "Relax" scene, and an empty shopping list.
    pub(super) fn new() -> Self {
        let house = House {
            lights: json!([
                { "id": "light.kitchen", "name": "Kitchen", "area": "Kitchen", "group": false, "members": [] },
                { "id": "light.sofa", "name": "Sofa", "area": "Living Room", "group": false, "members": [] },
            ]),
            scenes: json!([
                { "id": "scene.kitchen_relax", "name": "Relax", "area": "Kitchen" },
                { "id": "scene.living_room_relax", "name": "Relax", "area": "Living Room" },
            ]),
            ..House::default()
        };
        let house = Arc::new(Mutex::new(house));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let shared = house.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let _ = serve(stream, &shared);
            }
        });
        Self { url, house }
    }

    pub(super) fn client(&self) -> HomeAssistant {
        HomeAssistant::new(&self.url, "test")
    }

    /// The service calls so far, `domain.service {data}`, and none after.
    pub(super) fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.house.lock().unwrap().calls)
    }
}

/// One request on one connection, then the connection closes.
fn serve(stream: std::net::TcpStream, house: &Mutex<House>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or_default().to_owned();
    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header)?;
        if header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let data: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (status, reply) = answer(&path, data, &mut house.lock().unwrap());
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
}

fn answer(path: &str, data: Value, house: &mut House) -> (&'static str, String) {
    if path == "/api/template" {
        let template = data["template"].as_str().unwrap_or_default();
        let rendered = if template.contains("states.light if") {
            house.lights.to_string()
        } else if template.contains("states.scene") {
            house.scenes.to_string()
        } else if template.contains("states.todo") {
            json!([{ "id": "todo.shopping_list", "name": "Shopping list" }]).to_string()
        } else {
            "[]".to_owned()
        };
        return ("200 OK", rendered);
    }
    // Wikipedia's article summaries, served beside Home Assistant: every topic has an article.
    // A topic with no article of its own, whose search finds one that shares a word with it.
    if path.starts_with("/w/api.php") {
        return ("200 OK", json!({ "query": { "search": [{ "title": "International Men's Day" }] } }).to_string());
    }
    if let Some(title) = path.strip_prefix("/api/rest_v1/page/summary/") {
        let title = title.replace('_', " ").replace("%27", "'");
        if title.eq_ignore_ascii_case("norwegian international day") {
            return ("404 Not Found", "{}".into());
        }
        return ("200 OK", json!({ "type": "standard", "extract": format!("{title} is a test article.") }).to_string());
    }
    let Some(service) = path.strip_prefix("/api/services/") else { return ("404 Not Found", "{}".into()) };
    let (service, response) = match service.split_once('?') {
        Some((service, _)) => (service.replace('/', "."), true),
        None => (service.replace('/', "."), false),
    };
    house.calls.push(format!("{service} {data}"));
    match service.as_str() {
        "todo.get_items" => {
            ("200 OK", json!({ "service_response": { "todo.shopping_list": { "items": house.items } } }).to_string())
        }
        "todo.add_item" => {
            let uid = house.items.len().to_string();
            house.items.push(json!({ "summary": data["item"], "uid": uid, "status": "needs_action" }));
            ("200 OK", "[]".into())
        }
        _ if response => ("200 OK", json!({ "service_response": {} }).to_string()),
        _ => ("200 OK", "[]".into()),
    }
}

impl Worker {
    /// A worker for tests: no speech, listener, language model, cache or saved files, and Home
    /// Assistant only when given (a [`FakeHa`] client). Also the answer events and the reply ring's
    /// other end, which must live as long as the worker.
    pub(super) fn for_test(
        home_assistant: Option<HomeAssistant>,
    ) -> (Self, broadcast::Receiver<AssistantEvent>, rtrb::Consumer<i16>) {
        let config = AssistantConfig {
            wake_listener: None,
            wake_check_again: None,
            home: None,
            address: None,
            transit_stops: Vec::new(),
            contact: None,
            news_feeds: (Vec::new(), Vec::new()),
            price_area: None,
            home_assistant: None,
            wake: WakeWord::new("Jarvis"),
            llm: None,
            talk: None,
            speaker: None,
            room: None,
            honorific: None,
            honorific_female: None,
            voice_gender: None,
            renderer: None,
            often_spoken: Vec::new(),
            dump_utterances: None,
            unhandled: None,
            learned: None,
            timers_file: None,
            memory_file: None,
            tv: None,
            plex: None,
            screen_url: None,
            alerts: false,
            bedtime_light: 20,
            home_room: None,
            home_music: None,
            lockdown_music: String::new(),
            lockdown_volume: 50,
            open_source_music: String::new(),
            party: Party::new(None),
            norwegian_groceries: false,
            hear_again: false,
            whisper: None,
            activity: Arc::default(),
        };
        let (events, received) = broadcast::channel(256);
        let (reply, consumer) = rtrb::RingBuffer::new(SAMPLE_RATE as usize);
        let agent = "innestemme-test";
        let worker = Worker {
            events,
            reply,
            busy: Arc::default(),
            interrupted: Arc::default(),
            answer_cut: None,
            answer_named: Arc::default(),
            pause: Arc::default(),
            screen: Arc::default(),
            tts: Box::new(Silent),
            config,
            weather: Weather::new(agent),
            transit: Transit::new(agent, None, Vec::new()),
            power: None,
            news: News::new(agent, &[], &[]),
            // Nothing listens there: a look-up fails at once rather than reach Wikipedia.
            lookup: Lookup::at(agent, "http://127.0.0.1:9"),
            live: HashSet::new(),
            home_location: None,
            jokes: Jokes::default(),
            home_assistant,
            player: Player::new(None),
            tv: Tv::new(None),
            transcriber: Box::new(Deaf),
            name_checker: None,
            wake_check: None,
            conversation: Conversation::default(),
            said: VecDeque::new(),
            last_answer: None,
            said_again: false,
            speech_ended: None,
            last_lights: None,
            shopping: ShoppingList::default(),
            last_list: None,
            request_audio: Vec::new(),
            turn: None,
            timers: Timers::default(),
            memory: Memory::default(),
            notes_said: Vec::new(),
            previewing: false,
            request_addressed: false,
            request_unclear: false,
            persona: None,
            render: None,
            lead_turn: 0,
            chat_turn: 0,
            talked: None,
            draft_run: None,
            talk_people: (Vec::new(), None),
            talk_warmed: String::new(),
            talk_base_gone: false,
            talk_load: Default::default(),
            answer_announced: false,
            last_audio: None,
            room: None,
            warmed_prompt: String::new(),
            lockdown_volume: None,
            party_under_lockdown: false,
            party_restore: None,
            locked_down: false,
            light_undo_gone: None,
            lockdown_tv: None,
            open_source_party: false,
            threat_turn: 0,
            alarm: None,
            refreshed: None,
        };
        (worker, received, consumer)
    }
}

/// A conversation with a test worker.
pub(super) struct Dialog {
    pub(super) worker: Worker,
    events: broadcast::Receiver<AssistantEvent>,
    _reply: rtrb::Consumer<i16>,
}

impl Dialog {
    pub(super) fn new(ha: Option<&FakeHa>) -> Self {
        let (mut worker, events, reply) = Worker::for_test(ha.map(FakeHa::client));
        if let Some(ha) = ha {
            worker.lookup = Lookup::at("innestemme-test", &ha.url);
        }
        Self { worker, events, _reply: reply }
    }

    /// `text` heard in English, as the listener's only transcript; the answer spoken, if any.
    pub(super) fn say(&mut self, text: &str) -> Option<String> {
        self.say_in(Lang::English, text)
    }

    pub(super) fn say_in(&mut self, lang: Lang, text: &str) -> Option<String> {
        let heard = [Transcript { lang, text: text.to_owned(), score: 0.0 }];
        let now = Instant::now();
        self.worker.heard(&heard, &[], now, now, false);
        self.answers()
    }

    /// `text` heard in English in a draft, the first pause of `audio`; the answer spoken, if the
    /// draft was acted on.
    pub(super) fn draft(&mut self, text: &str, audio: &[i16]) -> Option<String> {
        let heard = vec![Transcript { lang: Lang::English, text: text.to_owned(), score: 0.0 }];
        self.worker.conversation.draft = Some((audio.to_vec(), heard));
        self.worker.act_on_draft();
        self.answers()
    }

    /// The answers spoken since the last call, one after another.
    pub(super) fn answers(&mut self) -> Option<String> {
        let mut answers = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            if let AssistantEvent::Answer { text } = event {
                answers.push(text);
            }
        }
        (!answers.is_empty()).then(|| answers.join(" "))
    }

    /// A request answered while nobody listens, as a background refresh does it (`data_sentences`,
    /// the web page's preview): composed with `previewing` set, nothing spoken.
    pub(super) fn compose_aside(&mut self, text: &str) -> Option<String> {
        self.worker.previewing = true;
        let answer = self.worker.compose(text, Lang::English);
        self.worker.previewing = false;
        answer
    }
}

fn said(answer: Option<String>) -> String {
    answer.unwrap_or_else(|| "<nothing said>".into())
}

#[test]
fn heard_tells_whether_words_will_follow() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let mut words = |text: &str| {
        let heard = [Transcript { lang: Lang::English, text: text.to_owned(), score: 0.0 }];
        let now = Instant::now();
        dialog.worker.heard(&heard, &[], now, now, false);
        let mut flag = None;
        let mut spoken = false;
        while let Ok(event) = dialog.events.try_recv() {
            match event {
                AssistantEvent::Heard { words, .. } => flag = Some(words),
                AssistantEvent::Answer { .. } => spoken = true,
                _ => {}
            }
        }
        (flag, spoken)
    };
    assert_eq!(words("Jarvis, turn on the kitchen lights"), (Some(true), true));
    assert_eq!(words("Jarvis, what's 5 plus 5"), (Some(true), true));
    assert_eq!(words("Jarvis, pause the music and turn on the kitchen lights"), (Some(true), true));
    // May end quietly: done without words, "never mind", and a request no rule takes (a language
    // model, when there is one, may ignore it). The flag errs toward false.
    // Nothing plays in the test, so it says so: the flag cannot know that ahead.
    assert_eq!(words("Jarvis, pause the music"), (Some(false), true));
    assert_eq!(words("Jarvis, never mind"), (Some(false), false));
    assert_eq!(words("Jarvis, purple monkey dishwasher"), (Some(false), true));
}

#[test]
fn a_light_request_without_a_room_asks_which_and_takes_the_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn on the lights")), "Which room?");
    assert!(ha.take_calls().is_empty());
    // Said without the name, in the follow-up window.
    assert_eq!(said(dialog.say("the kitchen")), "Okay, the kitchen lights are on.");
    assert_eq!(ha.take_calls(), [r#"light.turn_on {"entity_id":["light.kitchen"]}"#]);
}

#[test]
fn a_new_request_drops_the_light_room_question() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn off the lights")), "Which room?");
    assert_eq!(said(dialog.say("Jarvis, what time is it")), time_of_day(Lang::English));
    // The question is gone: a room alone, without the name, is the room talking.
    assert_eq!(dialog.say("the kitchen"), None);
    assert!(ha.take_calls().is_empty());
}

#[test]
fn a_scene_room_said_with_the_name_answers_which_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, activate the relax scene")), "Which room?");
    assert_eq!(said(dialog.say("Jarvis, the kitchen")), "Okay, relax.");
    assert_eq!(ha.take_calls(), [r#"scene.turn_on {"entity_id":"scene.kitchen_relax"}"#]);
}

#[test]
fn a_scene_room_said_without_the_name_answers_which_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, activate the relax scene")), "Which room?");
    assert_eq!(said(dialog.say("the kitchen")), "Okay, relax.");
    assert_eq!(ha.take_calls(), [r#"scene.turn_on {"entity_id":"scene.kitchen_relax"}"#]);
}

#[test]
fn arming_the_alarm_waits_for_yes() {
    let mut dialog = Dialog::new(None);
    assert_eq!(said(dialog.say("Jarvis, arm the alarm")), "Arm the alarm?");
    assert!(dialog.worker.conversation.pending_confirm.is_some());
    // "Yes" without the name reaches the alarm, here a missing Home Assistant.
    assert_eq!(said(dialog.say("yes")), "Home Assistant isn't connected yet.");
    assert!(dialog.worker.conversation.pending_confirm.is_none());
}

#[test]
fn no_leaves_the_alarm_and_other_words_are_the_room() {
    let mut dialog = Dialog::new(None);
    assert_eq!(said(dialog.say("Jarvis, turn on privacy mode")), "Turn on privacy mode?");
    // Not a yes or a no, without the name: the room talking, and the question still waits.
    assert_eq!(dialog.say("we should get going"), None);
    assert!(dialog.worker.conversation.pending_confirm.is_some());
    assert_eq!(said(dialog.say("no")), "Okay, I'll leave it.");
    assert!(dialog.worker.conversation.pending_confirm.is_none());
}

#[test]
fn the_shopping_list_takes_items_while_open() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, add to the shopping list")), "What should I add?");
    assert!(dialog.worker.conversation.list_is_open());
    let answer = said(dialog.say("milk"));
    assert!(answer.starts_with("Added milk."), "{answer}");
    // More items, without "add" or the name, while the list is open.
    let answer = said(dialog.say("eggs and butter"));
    assert!(answer.starts_with("Added eggs and butter."), "{answer}");
    assert_eq!(said(dialog.say("no, that's it")), "Okay, that's everything.");
    assert!(!dialog.worker.conversation.list_is_open());
    let added: Vec<String> = ha.take_calls().into_iter().filter(|c| c.starts_with("todo.add_item")).collect();
    assert_eq!(added.len(), 3, "{added:?}");
}

/// A request's audio up to a pause, and the same with the rest of the closing silence.
fn draft_audio() -> (Vec<i16>, Vec<i16>) {
    let draft = vec![1000i16; 20 * FRAME_SAMPLES];
    let mut whole = draft.clone();
    whole.resize(draft.len() + (vad::END_FRAMES - vad::DRAFT_FRAMES) as usize * FRAME_SAMPLES, 0);
    (draft, whole)
}

#[test]
fn a_whole_request_is_answered_from_its_draft() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let (draft, whole) = draft_audio();
    let answer = said(dialog.draft("Jarvis, what's on the shopping list?", &draft));
    assert!(answer.contains("shopping list is empty"), "{answer}");
    // The utterance's own end, 0.4 s later, is the same request: not answered again.
    dialog.worker.utterance(&whole, Instant::now());
    assert_eq!(dialog.answers(), None);
}

#[test]
fn a_request_that_goes_on_after_its_draft_is_answered_again() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let (draft, _) = draft_audio();
    assert!(dialog.draft("Jarvis, what's on the shopping list?", &draft).is_some());
    // The speaker went on after the pause: the longer utterance is a second request, and the
    // first answer stands. The cost of a draft acted on too soon.
    let mut longer = draft.clone();
    longer.resize(draft.len() + 30 * FRAME_SAMPLES, 1000);
    dialog.worker.transcriber = Box::new(Hears("Jarvis, what's on the shopping list for the weekend?"));
    dialog.worker.utterance(&longer, Instant::now());
    let answer = said(dialog.answers());
    assert!(answer.contains("shopping list is empty"), "{answer}");
}

#[test]
fn a_request_that_may_go_on_waits_for_its_end() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let (draft, _) = draft_audio();
    // "... in the kitchen", "... and eggs" may follow.
    for text in ["Jarvis, turn on the lights", "Jarvis, add milk", "Jarvis, what's on the shopping list and"] {
        assert_eq!(dialog.draft(text, &draft), None, "{text}");
        assert!(dialog.worker.conversation.draft.is_some(), "{text}: the draft waits for the utterance");
        assert!(ha.take_calls().is_empty(), "{text}");
    }
}

#[test]
fn a_timer_without_a_length_asks_for_one() {
    let mut dialog = Dialog::new(None);
    assert_eq!(said(dialog.say("Jarvis, set a timer")), "For how long?");
    assert!(dialog.worker.timers.awaiting_duration());
    let answer = said(dialog.say("ten minutes"));
    assert!(answer.contains("10 minutes"), "{answer}");
    assert!(!dialog.worker.timers.awaiting_duration());
}

#[test]
fn which_timer_takes_one_of_those_listed() {
    let mut dialog = Dialog::new(None);
    said(dialog.say("Jarvis, set a pasta timer for 10 minutes"));
    said(dialog.say("Jarvis, set an egg timer for 5 minutes"));
    let question = said(dialog.say("Jarvis, cancel the timer"));
    assert!(question.ends_with("Which one?"), "{question}");
    assert!(dialog.worker.timers.choosing());
    // A reply that names none of them is no answer: without the name it is the room.
    assert_eq!(dialog.say("okay"), None);
    assert!(dialog.worker.timers.choosing());
    let answer = said(dialog.say("the pasta one"));
    assert!(answer.to_lowercase().contains("pasta"), "{answer}");
    assert!(!dialog.worker.timers.choosing());
    let left = said(dialog.say("Jarvis, how much time is left"));
    assert_eq!(left, "5 minutes left.");
}

#[test]
fn remember_what_takes_the_next_words_as_the_note() {
    let mut dialog = Dialog::new(None);
    assert_eq!(said(dialog.say("Jarvis, remember something")), "Remember what?");
    assert!(dialog.worker.memory.asked_what());
    // Without the name and with no language model to judge it, words no rule knows are the room.
    assert_eq!(dialog.say("the spare key is in the kitchen drawer"), None);
    assert_eq!(said(dialog.say("Jarvis, remember something")), "Remember what?");
    let answer = said(dialog.say("Jarvis, the spare key is in the kitchen drawer"));
    assert!(answer.starts_with("Okay"), "{answer}");
    let answer = said(dialog.say("Jarvis, where is the spare key"));
    assert!(answer.contains("kitchen drawer"), "{answer}");
}

#[test]
fn forgetting_everything_waits_for_yes() {
    let mut dialog = Dialog::new(None);
    said(dialog.say("Jarvis, remember that the bins go out on Tuesday"));
    assert_eq!(said(dialog.say("Jarvis, forget everything")), "Forget everything I remember?");
    assert!(dialog.worker.memory.asked_to_forget());
    let answer = said(dialog.say("yes"));
    assert!(answer.starts_with("Okay"), "{answer}");
    let answer = said(dialog.say("Jarvis, what do you remember"));
    assert!(!answer.contains("bins"), "{answer}");
}

#[test]
fn a_preview_keeps_remember_what() {
    let mut dialog = Dialog::new(None);
    assert_eq!(said(dialog.say("Jarvis, remember something")), "Remember what?");
    // The web page's preview and a refresh ahead of time compose with `previewing` set.
    assert_eq!(said(dialog.compose_aside("what time is it")), time_of_day(Lang::English));
    assert!(dialog.worker.memory.asked_what());
    let answer = said(dialog.say("Jarvis, the spare key is in the kitchen drawer"));
    assert!(answer.starts_with("Okay"), "{answer}");
}

#[test]
fn a_refresh_keeps_which_room_for_the_lights() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn on the lights")), "Which room?");
    said(dialog.compose_aside("what time is it"));
    assert_eq!(said(dialog.say("the kitchen")), "Okay, the kitchen lights are on.");
}

#[test]
fn a_refresh_keeps_which_room_for_a_scene() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, activate the relax scene")), "Which room?");
    said(dialog.compose_aside("what time is it"));
    assert_eq!(said(dialog.say("Jarvis, the kitchen")), "Okay, relax.");
}

#[test]
fn a_refresh_keeps_a_question_waiting_for_yes() {
    let mut dialog = Dialog::new(None);
    assert_eq!(said(dialog.say("Jarvis, arm the alarm")), "Arm the alarm?");
    said(dialog.compose_aside("what time is it"));
    assert!(dialog.worker.conversation.pending_confirm.is_some());
}

#[test]
fn a_refresh_keeps_the_shopping_list_open() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, add to the shopping list")), "What should I add?");
    said(dialog.compose_aside("what time is it"));
    assert!(dialog.worker.conversation.list_is_open());
}

#[test]
fn a_refresh_keeps_for_how_long() {
    let mut dialog = Dialog::new(None);
    assert_eq!(said(dialog.say("Jarvis, set a timer")), "For how long?");
    said(dialog.compose_aside("what time is it"));
    assert!(dialog.worker.timers.awaiting_duration());
}

#[test]
fn a_web_button_keeps_which_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn on the lights")), "Which room?");
    assert_eq!(dialog.worker.typed("what time is it"), time_of_day(Lang::English));
    assert!(dialog.worker.conversation.pending_lights.is_some());
}

#[test]
fn a_preview_of_a_read_request_keeps_which_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn on the lights")), "Which room?");
    // The web page's "hear the answer" for a request that switches something is not run at all.
    assert!(matches!(dialog.worker.preview("turn on the kitchen lights"), Preview::NotRun(_)));
    assert_eq!(said(dialog.say("the kitchen")), "Okay, the kitchen lights are on.");
}

#[test]
fn norwegian_lights_ask_which_room_in_norwegian() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say_in(Lang::Norwegian, "Jarvis, skru på lyset")), "Hvilket rom?");
    let answer = said(dialog.say_in(Lang::Norwegian, "kjøkkenet"));
    assert!(answer.starts_with("Ok"), "{answer}");
    assert_eq!(ha.take_calls(), [r#"light.turn_on {"entity_id":["light.kitchen"]}"#]);
}

/// A question asked `by` earlier than it was.
fn asked_earlier(at: &mut Instant, by: Duration) {
    *at -= by;
}

#[test]
fn which_room_for_the_lights_goes_after_its_window() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn on the lights")), "Which room?");
    let (_, at) = dialog.worker.conversation.pending_lights.as_mut().unwrap();
    asked_earlier(at, ROOM_WINDOW + Duration::from_secs(1));
    assert_eq!(dialog.worker.awaiting(), None);
    // Even with the name, a room said long after is not the answer.
    assert_eq!(said(dialog.say("Jarvis, the kitchen")), "Sorry, I can't help with that yet.");
    assert!(ha.take_calls().is_empty());
    assert!(dialog.worker.conversation.pending_lights.is_none());
}

#[test]
fn which_room_for_a_scene_goes_after_its_window() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, activate the relax scene")), "Which room?");
    let (_, at) = dialog.worker.conversation.pending_scene.as_mut().unwrap();
    asked_earlier(at, ROOM_WINDOW + Duration::from_secs(1));
    assert_eq!(dialog.worker.awaiting(), None);
    assert_eq!(said(dialog.say("Jarvis, the kitchen")), "Sorry, I can't help with that yet.");
    assert!(ha.take_calls().iter().all(|call| !call.starts_with("scene.")));
}

#[test]
fn a_yes_after_the_confirm_window_is_the_room() {
    let mut dialog = Dialog::new(None);
    assert_eq!(said(dialog.say("Jarvis, arm the alarm")), "Arm the alarm?");
    let (_, at) = dialog.worker.conversation.pending_confirm.as_mut().unwrap();
    asked_earlier(at, CONFIRM_WINDOW + Duration::from_secs(1));
    assert_eq!(dialog.worker.awaiting(), None);
    // In the follow-up window, without the name: no longer taken as the reply.
    assert_eq!(dialog.say("yes"), None);
}

#[test]
fn never_mind_drops_every_question() {
    let ha = FakeHa::new();
    for asks in [
        "Jarvis, turn on the lights",
        "Jarvis, activate the relax scene",
        "Jarvis, arm the alarm",
        "Jarvis, add to the shopping list",
        "Jarvis, set a timer",
        "Jarvis, remember something",
        "Jarvis, what's therapy",
    ] {
        let mut dialog = Dialog::new(Some(&ha));
        said(dialog.say(asks));
        assert!(dialog.worker.awaiting().is_some(), "{asks}");
        // Ends quietly, or is the reply ("Okay, I'll leave it."): either way nothing waits on.
        dialog.say("Jarvis, never mind");
        assert_eq!(dialog.worker.awaiting(), None, "{asks}");
        let conversation = &dialog.worker.conversation;
        assert!(conversation.pending_lights.is_none() && conversation.pending_scene.is_none(), "{asks}");
        assert!(conversation.pending_confirm.is_none() && conversation.list_open.is_none(), "{asks}");
        assert!(conversation.pending_choice.is_none(), "{asks}");
    }
}

#[test]
fn an_answer_that_ends_the_conversation_takes_the_closed_follow_up_with_it() {
    let mut dialog = Dialog::new(None);
    // As a skill that closes the window (party mode) and then ends without an answer.
    dialog.worker.conversation.follow_up_closed = true;
    assert_eq!(dialog.say("Jarvis, never mind"), None);
    assert!(!dialog.worker.conversation.follow_up());
    assert!(!dialog.worker.conversation.follow_up_closed);
    // The next answer opens its window as usual.
    assert_eq!(said(dialog.say("Jarvis, what time is it")), time_of_day(Lang::English));
    assert!(dialog.worker.conversation.follow_up());
}

#[test]
fn an_interrupt_with_nothing_asked_after_it_is_cleared() {
    let mut dialog = Dialog::new(None);
    // The wake word said over an answer, and then nothing.
    dialog.worker.interrupted.store(true, Relaxed);
    dialog.worker.woken(Instant::now(), WakeName::Heard);
    dialog.worker.end_turn(TurnEnd::Silent);
    assert!(!dialog.worker.interrupted.load(Relaxed));
    assert!(dialog.worker.conversation.wake.is_none());
}

#[test]
fn every_question_asked_back_holds_the_lead_in_and_goes_with_a_new_request() {
    let ha = FakeHa::new();
    let weather = "what's the weather";
    let setups: [(&[&str], Awaiting); 9] = [
        (&["Jarvis, what's therapy"], Awaiting::Choice),
        (&["Jarvis, turn on the lights"], Awaiting::LightsRoom),
        (&["Jarvis, activate the relax scene"], Awaiting::SceneRoom),
        (&["Jarvis, arm the alarm"], Awaiting::Confirm),
        (&["Jarvis, add to the shopping list"], Awaiting::ListItems),
        (&["Jarvis, set a timer"], Awaiting::TimerDuration),
        (
            &[
                "Jarvis, set a pasta timer for 10 minutes",
                "Jarvis, set an egg timer for 5 minutes",
                "Jarvis, cancel the timer",
            ],
            Awaiting::WhichTimer,
        ),
        (&["Jarvis, remember something"], Awaiting::RememberWhat),
        (&["Jarvis, remember that the bins go out on Tuesday", "Jarvis, forget everything"], Awaiting::Forget),
    ];
    for (asks, awaiting) in setups {
        let mut dialog = Dialog::new(Some(&ha));
        dialog.worker.render = Some(RenderAhead::spawn(Box::new(Silent)).unwrap());
        assert!(dialog.worker.lead_in(weather, Lang::English).is_some(), "a lead-in when nothing is asked");
        for ask in asks {
            said(dialog.say(ask));
        }
        assert_eq!(dialog.worker.awaiting(), Some(awaiting), "{asks:?}");
        assert_eq!(dialog.worker.lead_in(weather, Lang::English), None, "{asks:?}");
        // A preview leaves it; a new request said to the assistant drops it.
        said(dialog.compose_aside("what time is it"));
        assert_eq!(dialog.worker.awaiting(), Some(awaiting), "{asks:?}");
        assert_eq!(said(dialog.say("Jarvis, what time is it")), time_of_day(Lang::English), "{asks:?}");
        assert_eq!(dialog.worker.awaiting(), None, "{asks:?}");
    }
}

#[test]
fn a_follow_on_goes_on_from_the_weather_to_inside() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    // With nothing answered before, it is the room talking.
    assert_eq!(dialog.say("What about inside?"), None);
    assert_eq!(said(dialog.say("Jarvis, what's the weather")), "Which place? Say, for example, the weather in London.");
    // In the follow-up window, without the name: the rooms' sensors, of which the fake has none.
    assert_eq!(
        said(dialog.say("What about inside?")),
        "I don't see a temperature sensor in any room in Home Assistant."
    );
}

#[test]
fn a_follow_on_goes_on_from_the_room_given_to_which_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn off the lights")), "Which room?");
    assert_eq!(said(dialog.say("the kitchen")), "Okay, the kitchen lights are off.");
    assert_eq!(said(dialog.say("and the living room")), "Okay, the living room lights are off.");
    assert_eq!(
        ha.take_calls(),
        [r#"light.turn_off {"entity_id":["light.kitchen"]}"#, r#"light.turn_off {"entity_id":["light.sofa"]}"#]
    );
}

#[test]
fn a_follow_on_switches_the_lights_in_another_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn off the kitchen lights")), "Okay, the kitchen lights are off.");
    assert_eq!(said(dialog.say("and the living room")), "Okay, the living room lights are off.");
    assert_eq!(
        ha.take_calls(),
        [r#"light.turn_off {"entity_id":["light.kitchen"]}"#, r#"light.turn_off {"entity_id":["light.sofa"]}"#]
    );
    // Not a room on its own: the room talking.
    assert_eq!(dialog.say("and the kitchen is a mess"), None);
    // After "never mind" there is no topic to go on from.
    said(dialog.say("Jarvis, turn off the kitchen lights"));
    assert_eq!(dialog.say("Jarvis, never mind"), None);
    assert_eq!(said(dialog.say("Jarvis, and the living room")), "Sorry, I can't help with that yet.");
    ha.take_calls();
    // A new session goes on from nothing said before it.
    dialog.worker.conversation.restart();
    assert_eq!(said(dialog.say("Jarvis, and the kitchen")), "Sorry, I can't help with that yet.");
    assert!(ha.take_calls().is_empty());
}

#[test]
fn a_follow_on_sets_another_timer() {
    let mut dialog = Dialog::new(None);
    let first = said(dialog.say("Jarvis, set a timer for 5 minutes"));
    assert!(first.contains("5 minutes"), "{first}");
    let second = said(dialog.say("and another for 10 minutes"));
    assert!(second.contains("10 minutes"), "{second}");
    // More than a length: the room talking.
    assert_eq!(dialog.say("and one for 5 minutes is enough"), None);
    let left = said(dialog.say("Jarvis, how much time is left"));
    assert!(left.contains("5 minutes") && left.contains("10 minutes"), "{left}");
}

#[test]
fn a_follow_on_asks_for_another_departure() {
    let mut dialog = Dialog::new(None);
    let unset = "I don't know where home is yet. Set address in the settings.";
    // Words no skill takes, with no topic to go on from.
    assert_eq!(said(dialog.say("Jarvis, and the tram to Fjellby")), "Sorry, I can't help with that yet.");
    assert_eq!(said(dialog.say("Jarvis, when's the next bus")), unset);
    // The test has no home, so the departures answer says so: the follow-on reached them.
    assert_eq!(said(dialog.say("and the tram to Fjellby")), unset);
    assert_eq!(dialog.say("and the bus is late"), None);
}

#[test]
fn a_follow_on_plays_the_same_music_in_another_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    // The fake has no speakers, so each answer says the room has none.
    let kitchen = said(dialog.say("Jarvis, pause the music in the kitchen"));
    assert!(kitchen.contains("kitchen"), "{kitchen}");
    let bedroom = said(dialog.say("and the bedroom"));
    assert!(bedroom.contains("bedroom"), "{bedroom}");
    assert_eq!(dialog.say("and the bedroom is a mess"), None);
}

#[test]
fn a_follow_on_sets_the_same_scene_in_another_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, relaxing light in the kitchen")), "Okay, relax.");
    assert_eq!(said(dialog.say("and the living room")), "Okay, relax.");
    assert_eq!(
        ha.take_calls(),
        [
            r#"scene.turn_on {"entity_id":"scene.kitchen_relax"}"#,
            r#"scene.turn_on {"entity_id":"scene.living_room_relax"}"#
        ]
    );
    assert_eq!(dialog.say("and the kitchen is a mess"), None);
    // A room given to "Which room?" makes the scene whole for the next one.
    assert_eq!(said(dialog.say("Jarvis, activate the relax scene")), "Which room?");
    assert_eq!(said(dialog.say("the kitchen")), "Okay, relax.");
    assert_eq!(said(dialog.say("and the living room")), "Okay, relax.");
    assert_eq!(
        ha.take_calls(),
        [
            r#"scene.turn_on {"entity_id":"scene.kitchen_relax"}"#,
            r#"scene.turn_on {"entity_id":"scene.living_room_relax"}"#
        ]
    );
}

#[test]
fn a_norwegian_follow_on_goes_on_in_norwegian() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let kitchen = said(dialog.say_in(Lang::Norwegian, "Jarvis, skru av lyset på kjøkkenet"));
    assert!(kitchen.starts_with("Ok, lyset") && kitchen.ends_with("er av."), "{kitchen}");
    let living_room = said(dialog.say_in(Lang::Norwegian, "og stua"));
    assert!(living_room.starts_with("Ok, lyset") && living_room.ends_with("er av."), "{living_room}");
    assert_eq!(
        ha.take_calls(),
        [r#"light.turn_off {"entity_id":["light.kitchen"]}"#, r#"light.turn_off {"entity_id":["light.sofa"]}"#]
    );
}

/// 15 November 2026: the assistant's own "Anything else?" came back as "Than anything else." and
/// went on the list, and "No, no more." got "Sorry, I can't help with that yet."
#[test]
fn the_open_list_ignores_its_own_question_and_closes_on_no() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let answer = said(dialog.say("Jarvis, add eggs to the shopping list"));
    assert!(answer.ends_with("Anything else?"), "{answer}");
    assert_eq!(dialog.say("Than anything else."), None);
    assert!(dialog.worker.conversation.list_is_open());
    assert_eq!(said(dialog.say("No, no more.")), "Okay, that's everything.");
    assert!(!dialog.worker.conversation.list_is_open());
    let added: Vec<String> = ha.take_calls().into_iter().filter(|c| c.starts_with("todo.add_item")).collect();
    assert_eq!(added, [r#"todo.add_item {"entity_id":"todo.shopping_list","item":"Eggs"}"#]);
    for no in ["no", "no more", "that's all", "nothing else", "no thanks", "nei", "det var alt"] {
        said(dialog.say("Jarvis, add milk to the shopping list"));
        assert_eq!(said(dialog.say(no)), "Okay, that's everything.", "{no}");
    }
}

/// 16 November 2026: "Slope the party." while the open source party played started it again.
#[test]
fn an_unclear_party_request_stops_the_party_that_plays() {
    let mut dialog = Dialog::new(None);
    // No party on: the words start nothing.
    assert_eq!(said(dialog.say("Jarvis, shop the party")), "Sorry, I can't help with that yet.");
    dialog.worker.open_source_party = true;
    // The test has no Hue bridge, so no party mode is on to stop; the request is the stop.
    assert_eq!(said(dialog.say("Jarvis, shop the party")), "There's no party on.");
    // Cheering is no stop.
    assert_eq!(dialog.say("great party"), None);
    // A question asked back takes the words as its reply.
    assert_eq!(said(dialog.say("Jarvis, remember something")), "Remember what?");
    assert_ne!(said(dialog.say("drop the party")), "There's no party on.");
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    dialog.worker.open_source_party = true;
    said(dialog.say("Jarvis, add eggs to the shopping list"));
    assert!(dialog.worker.conversation.list_is_open());
    assert_ne!(said(dialog.say("drop the party")), "There's no party on.");
}

/// 16 November 2026: "Hey, Jarvis stop the party." was answered from its draft, then a second
/// draft of the same speech 0.6 s later ("Hey Jarvis stop the party.") was answered again.
#[test]
fn a_later_draft_of_the_same_words_is_not_answered_again() {
    let mut dialog = Dialog::new(None);
    let (draft, _) = draft_audio();
    assert_eq!(said(dialog.draft("Hey, Jarvis stop the party.", &draft)), "There's no party on.");
    // A sound broke the pause and a new one followed: the same words, a little more audio.
    let mut later = draft.clone();
    later.resize(draft.len() + 4 * FRAME_SAMPLES, 0);
    assert_eq!(dialog.draft("Hey Jarvis stop the party.", &later), None);
    // The utterance's end follows the later draft: still the same request.
    let closing = (vad::END_FRAMES - vad::DRAFT_FRAMES) as usize * FRAME_SAMPLES;
    let mut whole = later.clone();
    whole.resize(later.len() + closing, 0);
    dialog.worker.utterance(&whole, Instant::now());
    assert_eq!(dialog.answers(), None);
    // Said again after the answer, in speech of its own: a new request.
    let again = vec![900i16; 20 * FRAME_SAMPLES];
    assert_eq!(said(dialog.draft("Hey Jarvis, stop the party.", &again)), "There's no party on.");
}

#[test]
fn a_later_draft_with_more_words_is_answered_at_its_end() {
    let mut dialog = Dialog::new(None);
    let (draft, _) = draft_audio();
    assert_eq!(said(dialog.draft("Jarvis, stop the party.", &draft)), "There's no party on.");
    // The speaker said it again before the utterance ended: a repeat, answered at the end.
    let mut later = draft.clone();
    later.resize(draft.len() + 20 * FRAME_SAMPLES, 1000);
    assert_eq!(dialog.draft("Jarvis, stop the party. Stop the party.", &later), None);
    let closing = (vad::END_FRAMES - vad::DRAFT_FRAMES) as usize * FRAME_SAMPLES;
    let mut whole = later.clone();
    whole.resize(later.len() + closing, 0);
    dialog.worker.utterance(&whole, Instant::now());
    assert_eq!(said(dialog.answers()), "There's no party on.");
}

/// 19 and 21 November 2026: "Leaving." and "You're leaving." after a wake word with the name were
/// dropped. Without the name they may be the room or the TV, and the routine turns off the house.
#[test]
fn leaving_heard_without_the_i_am_needs_the_name() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    dialog.worker.woken(Instant::now(), WakeName::Heard);
    let answer = said(dialog.say("You're leaving."));
    assert!(answer.contains("See you later"), "{answer}");
    let answer = said(dialog.say("Jarvis, leaving"));
    assert!(answer.contains("See you later"), "{answer}");
    // 13 Dec: "Hey Jarvis, I'm leaving." was heard as "I'm eating." and got "Enjoy your meal."
    let answer = said(dialog.say("Hey Jarvis, I'm eating."));
    assert!(answer.contains("See you later"), "{answer}");
    // In the follow-up window, without the name: not for the assistant.
    assert!(dialog.worker.conversation.follow_up());
    ha.take_calls();
    assert_eq!(dialog.say("Leaving."), None);
    assert_eq!(dialog.say("You're leaving."), None);
    assert_eq!(dialog.say("I'm eating."), None);
    // A wake word whose name check found no name is as unsure.
    dialog.worker.woken(Instant::now(), WakeName::Heard);
    dialog.worker.conversation.set_wake_named(Some(false));
    assert_eq!(dialog.say("You're leaving."), None);
    assert!(ha.take_calls().is_empty());
}

/// "Leaving now" is the routine as before, with the name or without it.
#[test]
fn leaving_now_runs_the_routine() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let answer = said(dialog.say("Jarvis, leaving now"));
    assert!(answer.contains("See you later"), "{answer}");
    assert!(dialog.worker.conversation.follow_up());
    let answer = said(dialog.say("leaving now"));
    assert!(answer.contains("See you later"), "{answer}");
}

/// 20 November 2026: "Soft music." after the wake word was dropped.
#[test]
fn a_kind_of_music_said_alone_plays_it() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    dialog.worker.woken(Instant::now(), WakeName::Heard);
    let bare = (dialog.say("Soft music."), ha.take_calls());
    // The fake house has no player: what matters is that it is the same request as "play soft music".
    assert_ne!(bare.0, None);
    dialog.worker.woken(Instant::now(), WakeName::Heard);
    assert_eq!(bare, (dialog.say("play soft music"), ha.take_calls()));
}

const THERAPY_QUESTION: &str = "Did you mean the temperature? Or should I look up therapy?";

/// What "what's the temperature" answers on its own, for a reply that chose it.
fn temperature_answer(ha: &FakeHa) -> String {
    said(Dialog::new(Some(ha)).say("Jarvis, what's the temperature"))
}

/// 21 November 2026: "What's therapy?" said right after a temperature question was looked up.
#[test]
fn a_topic_that_sounds_like_a_skill_word_asks_which() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
    assert_eq!(dialog.worker.awaiting(), Some(Awaiting::Choice));
    // Nothing is looked up before the reply, and the question needs no lead-in.
    dialog.worker.render = Some(RenderAhead::spawn(Box::new(Silent)).unwrap());
    dialog.worker.conversation.pending_choice = None;
    assert_eq!(dialog.worker.lead_in("what's therapy", Lang::English), None);
    assert!(dialog.worker.lead_in("what is a black hole", Lang::English).is_some());
}

#[test]
fn the_skill_word_or_the_first_one_picks_the_skill() {
    let ha = FakeHa::new();
    let expected = temperature_answer(&ha);
    assert!(!expected.contains("Wikipedia"), "{expected}");
    for reply in ["the temperature", "temperature", "the first one", "the first", "first"] {
        let mut dialog = Dialog::new(Some(&ha));
        assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
        // Without the name, in the follow-up window.
        assert_eq!(said(dialog.say(reply)), expected, "{reply}");
        assert_eq!(dialog.worker.awaiting(), None, "{reply}");
        // The reply made the request whole: it is the topic to go on from.
        assert_eq!(dialog.worker.conversation.last_request(), Some("what's the temperature"), "{reply}");
    }
}

#[test]
fn look_it_up_the_topic_or_the_second_one_picks_the_look_up() {
    let ha = FakeHa::new();
    for reply in ["look it up", "therapy", "the second one", "the second", "Wikipedia"] {
        let mut dialog = Dialog::new(Some(&ha));
        assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
        assert_eq!(said(dialog.say(reply)), "According to Wikipedia, therapy is a test article.", "{reply}");
        assert_eq!(dialog.worker.awaiting(), None, "{reply}");
    }
}

#[test]
fn no_never_mind_or_neither_ends_the_question() {
    let ha = FakeHa::new();
    for reply in ["no", "never mind", "neither"] {
        let mut dialog = Dialog::new(Some(&ha));
        assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
        assert_eq!(said(dialog.say(reply)), "Okay.", "{reply}");
        assert_eq!(dialog.worker.awaiting(), None, "{reply}");
        // It ends the conversation as "never mind" does: no follow-up window and no topic.
        assert!(!dialog.worker.conversation.follow_up(), "{reply}");
        assert_eq!(dialog.worker.conversation.last_request(), None, "{reply}");
        assert_eq!(dialog.say("the first one"), None, "{reply}");
    }
}

#[test]
fn yes_picks_the_skill() {
    let ha = FakeHa::new();
    let expected = temperature_answer(&ha);
    for reply in ["yes", "yeah", "yep", "yes please"] {
        let mut dialog = Dialog::new(Some(&ha));
        assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
        assert_eq!(said(dialog.say(reply)), expected, "{reply}");
    }
}

#[test]
fn the_question_heard_back_picks_nothing() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
    // The end of the question from the speaker, in the follow-up window: no look-up.
    for echo in ["look up therapy.", "should I look up therapy"] {
        assert_eq!(dialog.say(echo), None, "{echo}");
        assert_eq!(dialog.worker.awaiting(), Some(Awaiting::Choice), "{echo}");
    }
}

#[test]
fn a_new_session_drops_the_choice() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
    dialog.worker.conversation.restart();
    assert!(dialog.worker.conversation.pending_choice.is_none());
}

#[test]
fn the_choice_goes_quietly_after_its_window() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
    let choice = dialog.worker.conversation.pending_choice.as_mut().unwrap();
    asked_earlier(&mut choice.at, CHOICE_WINDOW + Duration::from_secs(1));
    assert_eq!(dialog.worker.awaiting(), None);
    // In the follow-up window, without the name: no longer taken as the reply.
    assert_eq!(dialog.say("the first one"), None);
    assert_eq!(dialog.answers(), None);
}

#[test]
fn other_words_after_the_choice_are_a_new_request() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
    // Not a choice, without the name: the room talking, and the question still waits.
    assert_eq!(dialog.say("we should get going"), None);
    assert_eq!(dialog.worker.awaiting(), Some(Awaiting::Choice));
    assert_eq!(said(dialog.say("Jarvis, what time is it")), time_of_day(Lang::English));
    assert_eq!(dialog.worker.awaiting(), None);
    assert!(dialog.worker.conversation.pending_choice.is_none());
}

/// 25 November 2026: "What is the Norwegian International Day?" got International Men's Day, a
/// search hit that shared one word with it. No article fits, so the chat model answers.
#[test]
fn a_search_hit_without_the_topic_goes_to_the_chat_model() {
    let ha = FakeHa::new();
    let chat = FakeChat::new("Norway's national day is the 17th of May.");
    let mut dialog = chat.dialog(Some(&ha));
    let answer = said(dialog.say("Jarvis, what is the Norwegian International Day?"));
    assert_eq!(answer, "Norway's national day is the 17th of May.");
    assert_eq!(last_asked(&chat), "what is the Norwegian International Day?");
    // Without a chat model the answer is that nothing was found, not the other article.
    let mut dialog = Dialog::new(Some(&ha));
    let answer = said(dialog.say("Jarvis, what is the Norwegian International Day?"));
    assert!(answer.starts_with("Sorry, I couldn't find anything about"), "{answer}");
}

#[test]
fn a_real_topic_is_looked_up_without_asking() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(
        said(dialog.say("Jarvis, what is a black hole?")),
        "According to Wikipedia, black hole is a test article."
    );
    assert_eq!(dialog.worker.awaiting(), None);
}

#[test]
fn a_typed_topic_that_sounds_like_a_skill_word_is_looked_up() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    // Typed words are spelt as meant, and a web button cannot hear the reply.
    assert_eq!(said(dialog.compose_aside("what's therapy")), "According to Wikipedia, therapy is a test article.");
    assert_eq!(dialog.worker.awaiting(), None);
}

#[test]
fn a_choice_answered_from_its_draft_is_not_answered_again() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let (draft, whole) = draft_audio();
    // A question is not acted on from its draft: "what's therapy" may go on.
    assert_eq!(dialog.draft("Jarvis, what's therapy?", &draft), None);
    dialog.worker.conversation.draft = None;
    assert_eq!(said(dialog.say("Jarvis, what's therapy?")), THERAPY_QUESTION);
    // A reply acted on from its draft is answered once: the utterance's end is the same reply.
    assert_eq!(said(dialog.draft("never mind", &draft)), "Okay.");
    dialog.worker.utterance(&whole, Instant::now());
    assert_eq!(dialog.answers(), None);
}

/// 22 November 2026: "What is Kibberry Toilet?" found nothing, and "Skibby toilet." said again
/// was dropped as the room talking.
fn misheard_look_up(dialog: &mut Dialog) {
    dialog.worker.ask_retry("What is Kibberry Toilet?", Some("Sorry, I couldn't find anything about Kibberry Toilet."));
    assert_eq!(dialog.worker.awaiting(), Some(Awaiting::Retry));
    dialog.worker.conversation.follow_up_until = Some(Instant::now() + FOLLOW_UP);
}

#[test]
fn a_name_said_again_after_a_miss_is_put_in_its_place() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    misheard_look_up(&mut dialog);
    // Without the name, in the follow-up window.
    assert_eq!(said(dialog.say("Skibby toilet.")), "According to Wikipedia, Skibby toilet is a test article.");
    assert_eq!(dialog.worker.awaiting(), None);
    assert_eq!(dialog.worker.conversation.last_request(), Some("What is Skibby toilet?"));
}

#[test]
fn a_request_after_a_miss_is_its_own() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    misheard_look_up(&mut dialog);
    assert_eq!(said(dialog.say("what time is it")), time_of_day(Lang::English));
    assert_eq!(dialog.worker.awaiting(), None);
}

#[test]
fn long_talk_after_a_miss_is_the_room() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    misheard_look_up(&mut dialog);
    assert_eq!(dialog.say("we should really get going to the shop now"), None);
}

/// 23 November 2026: a name said again was looked up again with 2.3 s of silence first.
#[test]
fn a_name_said_again_gets_the_look_up_s_lead_in() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    dialog.worker.render = Some(RenderAhead::spawn(Box::new(Silent)).unwrap());
    misheard_look_up(&mut dialog);
    assert!(dialog.worker.lead_in("Skibby toilet.", Lang::English).is_some());
    assert_eq!(dialog.worker.lead_in("Not at not all.", Lang::English), None);
}

/// 23 November 2026: "Not at not all." after a miss looked up "Who is Not at not all?".
#[test]
fn an_answer_after_a_miss_is_not_a_name() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    misheard_look_up(&mut dialog);
    let retry = dialog.worker.conversation.pending_retry.as_ref().unwrap();
    for reply in ["Not at not all.", "No.", "Never mind.", "Yeah.", "Okay."] {
        assert_eq!(retry.with(reply), None, "{reply}");
    }
}

#[test]
fn the_name_goes_quietly_after_its_window() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    misheard_look_up(&mut dialog);
    let retry = dialog.worker.conversation.pending_retry.as_mut().unwrap();
    asked_earlier(&mut retry.at, RETRY_WINDOW + Duration::from_secs(1));
    assert_eq!(dialog.worker.awaiting(), None);
    assert_eq!(dialog.say("Skibby toilet."), None);
}

#[test]
fn a_stop_not_found_takes_the_name_said_again() {
    let mut dialog = Dialog::new(None);
    dialog.worker.ask_retry("When is the next bus to Osla Esco?", Some("I couldn't find a stop called osla esco."));
    let retry = dialog.worker.conversation.pending_retry.as_ref().unwrap();
    assert_eq!(retry.with("Oslo S.").as_deref(), Some("When is the next bus to Oslo S?"));
    // An answer that found something asks nothing.
    dialog.worker.conversation.pending_retry = None;
    dialog.worker.ask_retry("When is the next bus to Oslo S?", Some("The next bus to Oslo S leaves in 4 minutes."));
    assert!(dialog.worker.conversation.pending_retry.is_none());
}

/// Ollama's chat API on a local port: every request streams `reply` back in small pieces, as the
/// model writes it. The requests' message lists are kept.
struct FakeChat {
    url: String,
    /// The answers' message lists.
    asked: Arc<Mutex<Vec<Value>>>,
    /// The warm-ups' message lists: requests that do not stream.
    warmed: Arc<Mutex<Vec<Value>>>,
    reply: Arc<Mutex<&'static str>>,
}

impl FakeChat {
    fn new(reply: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let reply = Arc::new(Mutex::new(reply));
        let warmed = Arc::new(Mutex::new(Vec::new()));
        let (kept, warm, replies) = (asked.clone(), warmed.clone(), reply.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let reply = *replies.lock().unwrap();
                let _ = Self::serve(stream, reply, &kept, &warm);
            }
        });
        Self { url, asked, warmed, reply }
    }

    fn serve(
        stream: std::net::TcpStream,
        reply: &str,
        asked: &Mutex<Vec<Value>>,
        warmed: &Mutex<Vec<Value>>,
    ) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        if request_line.starts_with("GET /api/ps") {
            // A server that has lost the model, as a new Ollama pod.
            let none = json!({ "models": [] }).to_string();
            let mut stream = stream;
            return write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{none}",
                none.len()
            );
        }
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            if header.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let mut stream = stream;
        if request["stream"] == false {
            warmed.lock().unwrap().push(request["messages"].clone());
            let done = json!({ "message": { "content": "M" }, "done": true }).to_string();
            return write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{done}",
                done.len()
            );
        }
        asked.lock().unwrap().push(request["messages"].clone());
        let mut lines = String::new();
        for piece in reply.split_inclusive(' ') {
            lines.push_str(&json!({ "message": { "content": piece }, "done": false }).to_string());
            lines.push('\n');
        }
        lines.push_str(&json!({ "message": { "content": "" }, "done": true }).to_string());
        lines.push('\n');
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{lines}",
            lines.len()
        )
    }

    fn dialog(&self, ha: Option<&FakeHa>) -> Dialog {
        let mut dialog = Dialog::new(ha);
        dialog.worker.config.talk =
            Some(voice_assistant::talk::Talk::new(&self.url, "gemma4:e2b", 4, Duration::from_secs(5)));
        dialog
    }

    /// The last request's messages, the system prompt first and without the base's four example
    /// exchanges after it.
    fn last_messages(&self) -> Value {
        let last = self.asked.lock().unwrap().last().cloned().unwrap_or(Value::Null);
        let messages = last.as_array().cloned().unwrap_or_default();
        Value::Array(messages.iter().take(1).chain(messages.iter().skip(9)).cloned().collect())
    }
}

/// 22 November 2026: "How are you feeling?", "Give me a cookie recipe." and "What do you know about
/// me?" went unanswered: no rule takes open talk.
#[test]
fn open_talk_goes_to_the_chat_model() {
    let chat = FakeChat::new("Butter, sugar and flour. Shall I go on?");
    let mut dialog = chat.dialog(None);
    // The answer's event goes out with its first sentence, before its audio; the rest follows as speech.
    assert_eq!(said(dialog.say("Jarvis, give me a cookie recipe.")), "Butter, sugar and flour.");
    assert_eq!(dialog.worker.conversation.recent_turns()[0].assistant, "Butter, sugar and flour. Shall I go on?");
    let messages = chat.last_messages();
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[1]["content"], "give me a cookie recipe.");
}

#[test]
fn a_reply_without_the_name_goes_on_with_the_conversation() {
    let chat = FakeChat::new("Then rest. Shall I dim the lights?");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, what should I cook tonight?").is_some());
    // In the follow-up window, without the name: the conversation goes on, with what came before.
    assert_eq!(said(dialog.say("I'm not that hungry, really.")), "Then rest.");
    let messages = chat.last_messages();
    assert_eq!(messages[1]["content"], "what should I cook tonight?");
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[3]["content"], "I'm not that hungry, really.");
}

/// 23 November 2026: "I feel sick." after the morning briefing was dropped as the room.
#[test]
fn a_reply_after_an_answer_to_the_name_goes_to_the_chat_model() {
    let chat = FakeChat::new("I'm sorry to hear that, sir.");
    let mut dialog = chat.dialog(None);
    assert_eq!(said(dialog.say("Jarvis, what time is it")), time_of_day(Lang::English));
    assert_eq!(said(dialog.say("I feel sick.")), "I'm sorry to hear that, sir.");
    let messages = chat.last_messages();
    assert_eq!(messages.as_array().unwrap().last().unwrap()["content"], "I feel sick.");
}

#[test]
fn words_after_an_answer_to_a_request_without_the_name_are_the_room() {
    let chat = FakeChat::new("Indeed.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, what time is it").is_some());
    // A follow-up without the name, itself a skill: what follows its answer may be the room.
    assert_eq!(said(dialog.say("what time is it")), time_of_day(Lang::English));
    assert_eq!(dialog.say("I'm not that hungry, really."), None);
    assert!(chat.asked.lock().unwrap().is_empty());
}

/// After the name said alone, words no rule takes go to the chat model, as after "Jarvis, ..." whole.
#[test]
fn open_talk_after_the_name_alone_goes_to_the_chat_model() {
    let chat = FakeChat::new("Rather well, sir.");
    let mut dialog = chat.dialog(None);
    said(dialog.say("Jarvis."));
    assert_eq!(said(dialog.say("How is your evening going?")), "Rather well, sir.");
    assert_eq!(chat.asked.lock().unwrap().len(), 1);
}

#[test]
fn words_without_the_name_after_the_window_are_the_room() {
    let chat = FakeChat::new("Indeed.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, what time is it").is_some());
    dialog.worker.conversation.follow_up_until = Some(Instant::now() - Duration::from_secs(1));
    assert_eq!(dialog.say("I feel sick."), None);
    assert!(chat.asked.lock().unwrap().is_empty());
}

/// 23 November 2026: "No I'm feeling sick like I'm not feeling well." in a chat was 9 words that do
/// not open like a request, and the room filter took them first.
#[test]
fn a_chat_reply_of_nine_words_goes_on() {
    let chat = FakeChat::new("Then take it easy today, sir.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, I feel safe.").is_some());
    assert_eq!(said(dialog.say("No I'm feeling sick like I'm not feeling well.")), "Then take it easy today, sir.");
    assert_eq!(chat.asked.lock().unwrap().len(), 2);
}

/// The last thing the chat model was asked, of all it was asked.
fn last_asked(chat: &FakeChat) -> String {
    let asked = chat.asked.lock().unwrap();
    let messages = asked.last().unwrap().as_array().unwrap();
    let user = messages.iter().rev().find(|m| m["role"] == "user").unwrap();
    user["content"].as_str().unwrap().to_owned()
}

/// A request for the chat model starts on its draft, and the utterance's end with the same words
/// takes that run: the model is asked once, and nothing is said before the end.
#[test]
fn the_chat_model_starts_on_the_draft() {
    let chat = FakeChat::new("Whales are wonderful dreamers, sir.");
    let mut dialog = chat.dialog(None);
    let said_now = dialog.draft("Jarvis, I had a strange dream about whales.", &[1; 4]);
    assert_eq!(said_now, None, "nothing before the utterance ends");
    assert!(dialog.worker.draft_run.is_some());
    assert_eq!(said(dialog.say("Jarvis, I had a strange dream about whales.")), "Whales are wonderful dreamers, sir.");
    assert!(dialog.worker.draft_run.is_none());
    assert_eq!(chat.asked.lock().unwrap().len(), 1);
}

/// More words after the draft stop its run; the whole request is asked again.
#[test]
fn more_words_after_the_draft_ask_the_chat_model_again() {
    let chat = FakeChat::new("The moon is a fine companion.");
    let mut dialog = chat.dialog(None);
    assert_eq!(dialog.draft("Jarvis, I was thinking about", &[1; 4]), None);
    assert!(dialog.worker.draft_run.is_some());
    // The run is stopped next: without this wait it could stop before the server saw it (CI, 28 Nov).
    let start = Instant::now();
    while chat.asked.lock().unwrap().is_empty() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(said(dialog.say("Jarvis, I was thinking about the moon tonight.")), "The moon is a fine companion.");
    assert_eq!(last_asked(&chat), "I was thinking about the moon tonight.");
    assert_eq!(chat.asked.lock().unwrap().len(), 2);
}

/// A wake whose name check said yes starts a run; a rule's answer to other words stops it before it
/// plays.
#[test]
fn a_rule_answer_stops_the_draft_run() {
    let chat = FakeChat::new("Indeed.");
    let mut dialog = chat.dialog(None);
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: Some(true) });
    dialog.draft("I was thinking about", &[1; 4]);
    assert!(dialog.worker.draft_run.is_some());
    assert_eq!(said(dialog.say("what time is it")), time_of_day(Lang::English));
    assert!(dialog.worker.draft_run.is_none());
}

/// A typed question while a spoken draft's run waits leaves that run to the voice.
#[test]
fn a_typed_question_leaves_the_draft_run() {
    let chat = FakeChat::new("Whales dream in songs, sir.");
    let mut dialog = chat.dialog(None);
    dialog.draft("Jarvis, I had a strange dream about whales.", &[1; 4]);
    assert!(dialog.worker.draft_run.is_some());
    dialog.compose_aside("I wonder about the deep sea");
    assert!(dialog.worker.draft_run.is_some());
    assert_eq!(said(dialog.say("Jarvis, I had a strange dream about whales.")), "Whales dream in songs, sir.");
    assert!(dialog.worker.draft_run.is_none());
}

/// A draft's run that is stopped takes no lead-in's turn: only the answer said does.
#[test]
fn a_stopped_draft_run_keeps_the_lead_in_turn() {
    let chat = FakeChat::new("Indeed, sir.");
    let mut dialog = chat.dialog(None);
    dialog.worker.render = Some(RenderAhead::spawn(Box::new(Silent)).unwrap());
    let before = dialog.worker.lead_turn;
    dialog.draft("Jarvis, I was thinking about", &[1; 4]);
    assert_eq!(dialog.worker.lead_turn, before);
    said(dialog.say("Jarvis, I was thinking about the moon tonight."));
    assert_eq!(dialog.worker.lead_turn, before.wrapping_add(1));
}

/// A draft a rule takes, or one said to nobody, starts no chat run.
#[test]
fn only_a_draft_for_the_chat_model_starts_it() {
    let chat = FakeChat::new("Indeed.");
    let mut dialog = chat.dialog(None);
    dialog.draft("Jarvis, what time is it", &[1; 4]);
    assert!(dialog.worker.draft_run.is_none());
    // A device wake whose name check has not said yes: most are the TV.
    let mut dialog = chat.dialog(None);
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: None });
    dialog.draft("I had a strange dream about whales", &[3; 4]);
    assert!(dialog.worker.draft_run.is_none());
    // No wake and no window: the room.
    let mut dialog = chat.dialog(None);
    dialog.draft("so I told him about the whales", &[2; 4]);
    assert!(dialog.worker.draft_run.is_none());
}

/// 23 November 2026: a chat reply said twice, as it got no answer, was 14 words and taken for the room.
#[test]
fn a_chat_reply_said_twice_goes_on() {
    let chat = FakeChat::new("I have no view on it, sir.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, do you believe in God?").is_some());
    let twice = "What about do you believe in Skibberty Toilet? Do you believe in Skibberty Toilet?";
    assert_eq!(said(dialog.say(twice)), "I have no view on it, sir.");
    assert_eq!(chat.asked.lock().unwrap().len(), 2);
}

/// A reply begun in the follow-up window that ends after it is heard as said in it.
#[test]
fn a_reply_begun_in_the_window_counts_however_long_it_goes_on() {
    let mut dialog = Dialog::new(None);
    let now = Instant::now();
    let six_seconds = vec![0i16; SAMPLE_RATE as usize * 6];
    dialog.worker.conversation.follow_up_until = Some(now - Duration::from_secs(2));
    dialog.worker.keep_window_for(&six_seconds, now);
    assert!(dialog.worker.conversation.follow_up());
    // Begun after the window: not in it.
    dialog.worker.conversation.follow_up_until = Some(now - Duration::from_secs(7));
    dialog.worker.keep_window_for(&six_seconds, now);
    assert!(!dialog.worker.conversation.follow_up());
}

/// A reply kept in the window and dropped leaves the window as it was, so the TV's next line, begun
/// after the window, does not count.
#[test]
fn a_dropped_reply_does_not_keep_the_window_open() {
    let mut dialog = Dialog::new(None);
    let ended = Instant::now() - Duration::from_secs(2);
    dialog.worker.conversation.follow_up_until = Some(ended - Duration::from_secs(1));
    // The room: long, and not opening like a request.
    dialog.worker.transcriber = Box::new(Hears("so I told him that the whole thing was never going to work out"));
    dialog.worker.utterance(&vec![0i16; SAMPLE_RATE as usize * 3], ended);
    assert_eq!(dialog.answers(), None);
    assert!(!dialog.worker.conversation.follow_up());
}

/// The name of an earlier turn does not carry over: a window opened by a turn without it takes no
/// chat reply.
#[test]
fn a_window_after_a_turn_without_the_name_takes_no_chat_reply() {
    let chat = FakeChat::new("Indeed.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, what time is it").is_some());
    // Then a turn that ends without a request, and a window opened after it.
    dialog.worker.end_turn(TurnEnd::Silent);
    dialog.worker.conversation.follow_up_until = Some(Instant::now() + FOLLOW_UP);
    assert_eq!(dialog.say("I feel sick."), None);
    assert!(chat.asked.lock().unwrap().is_empty());
}

/// 25 November 2026: an Ollama update started a pod without the model. Each request waited for the
/// load, gave up after 60 s and so made the server give it up too, until it was loaded by hand.
#[test]
fn a_server_without_the_model_gets_it_loaded_in_the_background() {
    let chat = FakeChat::new("Butter, sugar and flour, sir.");
    let mut dialog = chat.dialog(None);
    dialog.worker.keep_talk_loaded();
    let start = Instant::now();
    while !dialog.worker.talk_load.done.load(Relaxed) && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(dialog.worker.talk_load.done.load(Relaxed));
    assert!(chat.warmed.lock().unwrap().iter().any(|messages| messages == &json!([])));
    // The prompt cache went with the model: the base goes back in.
    dialog.worker.talk_warmed = "the old base".into();
    dialog.worker.keep_talk_warm();
    assert_ne!(dialog.worker.talk_warmed, "the old base");
}

#[test]
fn a_question_while_the_chat_model_loads_gets_the_fallback_at_once() {
    let chat = FakeChat::new("Butter, sugar and flour, sir.");
    let mut dialog = chat.dialog(None);
    dialog.worker.talk_load.loading.store(true, Relaxed);
    assert_eq!(said(dialog.say("Jarvis, give me a cookie recipe.")), "Sorry, I can't help with that yet.");
    assert!(chat.asked.lock().unwrap().is_empty());
}

#[test]
fn a_chat_model_that_is_down_leaves_the_fallback() {
    let mut dialog = Dialog::new(None);
    // Nothing listens there.
    dialog.worker.config.talk =
        Some(voice_assistant::talk::Talk::new("http://127.0.0.1:9", "gemma4:e2b", 4, Duration::from_secs(1)));
    assert_eq!(said(dialog.say("Jarvis, give me a cookie recipe.")), "Sorry, I can't help with that yet.");
}

#[test]
fn a_typed_question_gets_the_chat_answer_as_words() {
    let chat = FakeChat::new("Butter, sugar and flour, sir.");
    let mut dialog = chat.dialog(None);
    assert_eq!(said(dialog.compose_aside("give me a cookie recipe")), "Butter, sugar and flour, sir.");
    assert!(dialog.worker.talked.is_none());
}

/// After "Hey Jarvis" on the Voice PE the request comes without the name.
#[test]
fn open_talk_after_a_wake_word_with_the_name_goes_to_the_chat_model() {
    let chat = FakeChat::new("Butter, sugar and flour.");
    let mut dialog = chat.dialog(None);
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: Some(true) });
    assert_eq!(said(dialog.say("give me a cookie recipe")), "Butter, sugar and flour.");
}

/// 28 November 2026: "Hey Jarvis" and a breath, heard as "Oh", got chamomile tea from the chat
/// model. Sounds alone get no reply, and the device listens on for the request.
#[test]
fn a_sound_after_a_wake_word_with_the_name_gets_no_reply() {
    let chat = FakeChat::new("Perhaps a nice cup of chamomile tea would be soothing.");
    let mut dialog = chat.dialog(None);
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now() - Duration::from_secs(2), named: Some(true) });
    assert_eq!(dialog.say("Oh."), None);
    assert_eq!(dialog.say("Hmm, um."), None);
    assert!(chat.asked.lock().unwrap().is_empty());
    assert_eq!(said(dialog.say("give me a cookie recipe")), "Perhaps a nice cup of chamomile tea would be soothing.");
}

/// 29 and 30 November 2026: a pause after "Hey Jarvis" cut the turn. "Wow." got tea talk and
/// "So" a Mozart concerto from the chat model; "Of all the lights." got "The soft amber glow of the
/// floor lamps". A scrap gets no reply, a cut command a sorry, and neither reaches the chat model.
#[test]
fn a_cut_request_after_a_wake_word_does_not_reach_the_chat_model() {
    let chat = FakeChat::new("The sheer resilience of a good cup of tea is quite something.");
    let mut dialog = chat.dialog(None);
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now() - Duration::from_secs(2), named: Some(true) });
    assert_eq!(dialog.say("Wow."), None);
    assert_eq!(dialog.say("So"), None);
    assert_eq!(dialog.say("And then"), None);
    assert_eq!(said(dialog.say("Of all the lights.")), "Sorry, I didn't get that.");
    assert!(chat.asked.lock().unwrap().is_empty());
    assert_eq!(
        said(dialog.say("give me a cookie recipe")),
        "The sheer resilience of a good cup of tea is quite something."
    );
}

#[test]
fn open_talk_after_a_wake_word_without_the_name_is_the_room() {
    let chat = FakeChat::new("Indeed.");
    let mut dialog = chat.dialog(None);
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: Some(false) });
    assert_eq!(dialog.say("give me a cookie recipe"), None);
    assert!(chat.asked.lock().unwrap().is_empty());
}

/// 6 December 2026: wakes on the TV without the name got a joke ("Well, it's a funny one.") and
/// the weather ("What do you like about pork? It's cold! Should I come here?").
#[test]
fn the_tv_after_a_wake_without_the_name_gets_no_joke_or_weather() {
    let mut dialog = Dialog::new(None);
    for heard in ["Well, it's a funny one.", "What do you like about pork? It's cold! Should I come here?"] {
        dialog.worker.conversation.wake =
            Some(Wake { at: Instant::now() - Duration::from_secs(5), named: Some(false) });
        assert_eq!(dialog.say(heard), None, "{heard}");
    }
    // Asked for, the weather is still answered.
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now() - Duration::from_secs(5), named: Some(false) });
    assert!(dialog.say("What's the weather like today?").is_some());
}

/// 23 and 24 November 2026: a false wake on the TV, its first words dropped ("What a poster?"),
/// then "The nightmare." went to the chat model, which talked over the room.
#[test]
fn a_wake_word_without_the_name_stays_unnamed_after_the_first_words() {
    let chat = FakeChat::new("Nightmares are simply the mind's way of tidying up.");
    let mut dialog = chat.dialog(None);
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now() - Duration::from_secs(5), named: Some(false) });
    assert_eq!(dialog.say("What a poster?"), None);
    assert_eq!(dialog.say("The nightmare."), None);
    assert!(chat.asked.lock().unwrap().is_empty());
}

/// Stop over the answer, or the button: the conversation is over, so the words after it are the
/// room, and a later chat starts afresh.
#[test]
fn a_stop_over_the_answer_ends_the_conversation() {
    let chat = FakeChat::new("Then rest. Shall I dim the lights?");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, what should I cook tonight?").is_some());
    dialog.worker.stopped("button");
    assert!(!dialog.worker.conversation.follow_up());
    assert_eq!(dialog.say("I'm not that hungry, really."), None);
    assert_eq!(chat.asked.lock().unwrap().len(), 1);
    assert!(dialog.say("Jarvis, give me a cookie recipe.").is_some());
    assert_eq!(chat.asked.lock().unwrap().len(), 2);
    assert_eq!(chat.last_messages()[1]["content"], "give me a cookie recipe.");
}

/// "Jarvis, stop" over the answer: the name check's audio ends with the name, so "stop" comes as
/// the request after the answer was cut. It ends the conversation, and is not "stop the music".
#[test]
fn a_stop_after_the_answer_was_cut_ends_the_conversation() {
    let chat = FakeChat::new("Then rest. Shall I dim the lights?");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, what should I cook tonight?").is_some());
    dialog.worker.answer_cut = Some(Instant::now());
    dialog.worker.woken(Instant::now(), WakeName::Heard);
    assert_eq!(dialog.say("Stop! Stop!"), None);
    assert!(!dialog.worker.conversation.follow_up());
    assert!(dialog.worker.conversation.recent_turns().is_empty());
    assert_eq!(dialog.worker.answer_cut, None);
}

#[test]
fn a_request_after_the_answer_was_cut_is_a_request() {
    let mut dialog = Dialog::new(None);
    dialog.worker.answer_cut = Some(Instant::now());
    dialog.worker.woken(Instant::now(), WakeName::Heard);
    assert_eq!(said(dialog.say("what time is it")), time_of_day(Lang::English));
    assert_eq!(dialog.worker.answer_cut, None);
}

#[test]
fn the_chat_answer_heard_back_goes_nowhere() {
    let chat = FakeChat::new("Anything else? The bins go out on Tuesday morning.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, tell me something about the week").is_some());
    // The end of the answer from the speaker, in the follow-up window, a word misheard.
    assert_eq!(dialog.say("the bins go out on Tuesday mourning"), None);
    assert_eq!(chat.asked.lock().unwrap().len(), 1);
}

#[test]
fn a_long_reply_without_the_name_is_the_room() {
    let chat = FakeChat::new("Indeed. And you?");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, how do you feel about winter").is_some());
    assert_eq!(dialog.say("so I told him that the whole thing was never going to work out with the car"), None);
    assert_eq!(chat.asked.lock().unwrap().len(), 1);
}

/// 22 November 2026: "Can you tell me a poem?" after "How are you feeling?" was dropped as the room.
#[test]
fn open_talk_after_small_talk_goes_on_without_the_name() {
    let chat = FakeChat::new("The sea is wide. Shall I go on?");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, how are you feeling?").is_some());
    assert!(chat.asked.lock().unwrap().is_empty());
    assert_eq!(said(dialog.say("Can you tell me a poem?")), "The sea is wide.");
}

/// 27 November 2026: the TV in each follow-up window kept a chat going for 3 to 6 answers ("Hi
/// Moscasia. Hi Scott.", "Sama Sam.", "It's again on his head again."). One reply goes on without the
/// name; after that the name is needed again.
#[test]
fn a_chat_goes_on_without_the_name_for_one_reply() {
    let chat = FakeChat::new("Indeed, sir.");
    let mut dialog = chat.dialog(None);
    assert_eq!(said(dialog.say("Jarvis, do you like the east?")), "Indeed, sir.");
    assert_eq!(said(dialog.say("Hi Moscasia. Hi Scott.")), "Indeed, sir.");
    assert_eq!(dialog.say("Sama Sam."), None);
    assert_eq!(chat.asked.lock().unwrap().len(), 2);
    // The name again opens one more reply.
    assert_eq!(said(dialog.say("Jarvis, I feel safe.")), "Indeed, sir.");
    assert_eq!(said(dialog.say("Not at home though.")), "Indeed, sir.");
    assert_eq!(chat.asked.lock().unwrap().len(), 4);
}

/// 27 November 2026: the prompt said "sir", "ma'am" or nothing by the voice of each wake word, and
/// each change made the server read all of it again (7 s to the first sentence). It says "sir" for
/// everyone now, and the answer is turned to whoever speaks.
#[test]
fn a_chat_answer_addresses_whoever_speaks_with_one_prompt() {
    let chat = FakeChat::new("Very well, sir. Sleep well.");
    let mut dialog = chat.dialog(None);
    dialog.worker.config.honorific = Some("sir".into());
    let mut persona = voice_assistant::persona::Persona::new("sir").with_others(&["ma'am", ""]);
    persona.address("ma'am");
    dialog.worker.persona = Some(persona);
    assert_eq!(said(dialog.say("Jarvis, I feel safe.")), "Very well, ma'am.");
    let ma_am = chat.last_messages()[0]["content"].as_str().unwrap().to_owned();
    assert!(ma_am.contains("Address the person as \"sir\""), "{ma_am}");
    dialog.worker.persona.as_mut().unwrap().address("");
    assert_eq!(said(dialog.say("Jarvis, I feel safe.")), "Very well.");
    assert_eq!(chat.last_messages()[0]["content"].as_str().unwrap(), ma_am);
}

/// 27 November 2026: "Turn off the sticks." went to the chat model, which said "The sticks are
/// currently positioned where they need to be.": a command no rule takes is not talk.
#[test]
fn a_misheard_command_does_not_go_to_the_chat_model() {
    let chat = FakeChat::new("The sticks are currently positioned where they need to be.");
    let mut dialog = chat.dialog(None);
    assert_eq!(said(dialog.say("Jarvis, turn off the sticks.")), "Sorry, I didn't get that.");
    assert!(chat.asked.lock().unwrap().is_empty());
}

/// 27 November 2026: "Cole it's a very flaxy deck outside." from the TV after the weather was
/// answered by the chat model, and the TV's next words went on with it. Only words shaped like talk
/// to it go on now, and only one reply.
#[test]
fn after_a_skill_answer_one_reply_goes_to_the_chat_model() {
    let chat = FakeChat::new("Quite so, sir.");
    let mut dialog = chat.dialog(None);
    assert_eq!(said(dialog.say("Jarvis, what time is it")), time_of_day(Lang::English));
    assert_eq!(dialog.say("Cole it's a very flaxy deck outside."), None);
    assert_eq!(said(dialog.say("I'm freezing out here.")), "Quite so, sir.");
    assert_eq!(dialog.say("Other in this climate."), None);
    assert_eq!(chat.asked.lock().unwrap().len(), 1);
}

/// 6-13 December 2026: each of the 11 spoken chat answers went to words nobody said to it.
/// "Okay." after good night got "Say: what would you like to discuss next?", "Mm-hmm." after the
/// camera answer "Perhaps a good book would improve your spirits.", "It worked, let's go." the
/// scent of coffee.
#[test]
fn an_acknowledgement_or_the_room_after_an_answer_gets_no_chat_reply() {
    let chat = FakeChat::new("Perhaps a good book would improve your spirits.");
    let mut dialog = chat.dialog(None);
    for heard in
        ["Okay.", "Mm-hmm.", "Um nice one.", "I suppose.", "It worked, let's go.", "Will be a function of that."]
    {
        assert_eq!(said(dialog.say("Jarvis, what time is it")), time_of_day(Lang::English));
        assert_eq!(dialog.say(heard), None, "{heard}");
    }
    assert!(chat.asked.lock().unwrap().is_empty());
}

/// 6-13 December 2026: misheard words after "Hey Jarvis" got a meaning from the chat model:
/// "Proposal cat." "Cats are creatures of mystery and comfort.", "So maybe there's a small"
/// chamomile tea. They get the sorry a misheard command gets.
#[test]
fn misheard_words_with_the_name_get_a_sorry_not_the_chat_model() {
    let chat = FakeChat::new("Perhaps a soothing cup of chamomile tea would be agreeable.");
    let mut dialog = chat.dialog(None);
    assert_eq!(said(dialog.say("Jarvis, proposal cat.")), "Sorry, I didn't get that.");
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now() - Duration::from_secs(2), named: Some(true) });
    assert_eq!(said(dialog.say("So maybe there's a small")), "Sorry, I didn't get that.");
    assert!(chat.asked.lock().unwrap().is_empty());
    // Talk shaped like talk still goes to it.
    assert_eq!(
        said(dialog.say("Jarvis, do you like tea?")),
        "Perhaps a soothing cup of chamomile tea would be agreeable."
    );
}

/// A chat said to with the name after its follow-up window closed goes on with the model, whatever
/// its words' shape (review of #178).
#[test]
fn a_chat_with_the_name_after_its_window_goes_on() {
    let chat = FakeChat::new("Kind of Blue, without question.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, do you like jazz?").is_some());
    dialog.worker.conversation.follow_up_until = Some(Instant::now() - Duration::from_secs(1));
    assert_eq!(said(dialog.say("Jarvis, the second album sounds good.")), "Kind of Blue, without question.");
    assert_eq!(chat.asked.lock().unwrap().len(), 2);
}

/// The model's sorry for words it could not make sense of opens no chat: the room's next words still
/// face the filters (review of #178).
#[test]
fn the_models_sorry_opens_no_chat() {
    let chat = FakeChat::new("Sorry, sir, I didn't get that.");
    let mut dialog = chat.dialog(None);
    assert_eq!(said(dialog.say("Jarvis, do you like brass?")), "Sorry, sir, I didn't get that.");
    assert_eq!(dialog.say("Base on the 6."), None);
    assert_eq!(chat.asked.lock().unwrap().len(), 1);
}

/// In a chat, an acknowledgement is a reply only to a question the model asked.
#[test]
fn an_acknowledgement_in_a_chat_answers_only_a_question() {
    let chat = FakeChat::new("Coltrane, mostly.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, do you like jazz?").is_some());
    assert_eq!(dialog.say("Okay."), None);
    let chat = FakeChat::new("Shall I tell you about Coltrane?");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, do you like jazz?").is_some());
    assert!(dialog.say("Yes.").is_some());
    assert_eq!(chat.asked.lock().unwrap().len(), 2);
}

/// 22 November 2026: "Sir." from the end of "What sort of cookies are you in the mood for, sir?"
/// was answered.
#[test]
fn a_word_of_the_chat_answer_heard_back_goes_nowhere() {
    let chat = FakeChat::new("What sort of cookies are you in the mood for, sir?");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, give me a recipe for cookies").is_some());
    assert_eq!(dialog.say("Sir."), None);
    assert_eq!(chat.asked.lock().unwrap().len(), 1);
    // A short reply of its own still goes on.
    assert!(dialog.say("Chocolate ones.").is_some());
}

/// 22 November 2026: "Tell me." after an answer about a Bible quote was dropped as the answer
/// heard back, as an earlier answer had said "Please tell me your desire."
#[test]
fn a_short_reply_in_words_said_earlier_goes_on() {
    let chat = FakeChat::new("You want what, sir? Please tell me your desire.");
    let mut dialog = chat.dialog(None);
    assert!(dialog.say("Jarvis, I want").is_some());
    *chat.reply.lock().unwrap() = "Psalm 23 is rather profound. It speaks of comfort.";
    assert!(dialog.say("Jarvis, what is your favourite Bible quote?").is_some());
    assert!(dialog.say("Tell me.").is_some());
    assert_eq!(chat.asked.lock().unwrap().len(), 3);
}

/// The history's start stays the same between answers: the server's prompt cache holds it only so.
#[test]
fn the_history_is_cut_in_blocks() {
    let mut dialog = Dialog::new(None);
    let conversation = &mut dialog.worker.conversation;
    for n in 0..12 {
        conversation.remember(&format!("question {n}"), format!("answer {n}"));
    }
    assert_eq!(conversation.recent_turns()[0].user, "question 0");
    assert!(!conversation.history_cut);
    // The 13th cuts it to the last four at once, and the cache is to be read again.
    conversation.remember("question 12", "answer 12".into());
    let turns = conversation.recent_turns();
    assert_eq!(turns.len(), 4);
    assert_eq!(turns[0].user, "question 9");
    assert!(conversation.history_cut);
    conversation.remember("question 13", "answer 13".into());
    assert_eq!(conversation.recent_turns()[0].user, "question 9");
}

/// 23 November 2026: the 08:17 briefing and a chat about feeling sick came back as history at 08:53.
#[test]
fn a_conversation_that_is_over_does_not_come_back() {
    let mut dialog = Dialog::new(None);
    let conversation = &mut dialog.worker.conversation;
    conversation.remember("Good morning.", "Good morning! It's 07:57.".into());
    let (at, _) = conversation.history.back_mut().unwrap();
    asked_earlier(at, HISTORY_MAX_AGE + Duration::from_secs(1));
    assert!(conversation.recent_turns().is_empty());
    conversation.remember("What's your favourite Bible?", "The Book of Job.".into());
    let turns = conversation.recent_turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].user, "What's your favourite Bible?");
}

/// A long rule answer (the briefing) is kept as its first sentences, for the chat model to read.
#[test]
fn a_long_rule_answer_is_kept_short() {
    let mut dialog = Dialog::new(None);
    let briefing = "Good morning! It's 07:57. It's minus 1 degree in Oslo. Partly cloudy. The high today is 0 \
                    degrees. On the shopping list: milk, bread and butter. In the news. From BBC News: Longest-ever \
                    UN climate talks end with no deal as deep divisions exposed.";
    dialog.worker.conversation.remember_rule("Good morning.", briefing);
    let kept = &dialog.worker.conversation.recent_turns()[0].assistant;
    assert!(kept.starts_with("Good morning! It's 07:57."), "{kept}");
    assert!(kept.split_whitespace().count() <= 30, "{kept}");
    assert!(!kept.contains("BBC"), "{kept}");
    dialog.worker.conversation.remember_rule("What time is it?", "It's 07:57.");
    assert_eq!(dialog.worker.conversation.recent_turns()[1].assistant, "It's 07:57.");
}

#[test]
fn the_history_keeps_the_model_s_own_words() {
    let chat = FakeChat::new("I **love** it — truly. ");
    let mut dialog = chat.dialog(None);
    assert_eq!(said(dialog.say("Jarvis, do you like jazz?")), "I love it, truly.");
    // As the model wrote them, which the server's cache holds.
    assert_eq!(dialog.worker.conversation.recent_turns()[0].assistant, "I **love** it — truly. ");
}

/// 22 November 2026: "I'm sad" in the middle of a chat got the fixed "Sorry about that. Tomorrow's
/// another day.", which broke the thread.
#[test]
fn small_talk_in_a_chat_goes_to_the_chat_model() {
    let chat = FakeChat::new("Then let us talk it through, sir.");
    let mut dialog = chat.dialog(None);
    // Before the model has answered: the fixed small talk answer.
    assert!(dialog.say("Jarvis, how are you?").is_some());
    assert!(chat.asked.lock().unwrap().is_empty());
    assert!(dialog.say("Jarvis, tell me about your day").is_some());
    assert_eq!(said(dialog.say("I'm sad")), "Then let us talk it through, sir.");
    assert_eq!(chat.asked.lock().unwrap().len(), 2);
    // "Goodbye" keeps its own answer.
    let goodbye = dialog.say("Jarvis, goodbye");
    assert_eq!(chat.asked.lock().unwrap().len(), 2, "{goodbye:?}");
}

/// The cut history goes into the chat model's cache before the next request, which then extends it.
#[test]
fn a_cut_history_is_read_again_after_the_answer() {
    let chat = FakeChat::new("Indeed.");
    let mut dialog = chat.dialog(None);
    for n in 0..12 {
        dialog.worker.conversation.remember(&format!("question {n}"), format!("answer {n}"));
    }
    assert!(dialog.say("Jarvis, tell me something").is_some());
    // The warm-up runs on a thread of its own.
    let start = Instant::now();
    while chat.warmed.lock().unwrap().is_empty() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let warmed = chat.warmed.lock().unwrap().last().cloned().unwrap();
    // The base and the four exchanges kept, ending with the last answer.
    let messages = warmed.as_array().unwrap();
    assert_eq!(messages.len(), 1 + 8 + 2 * 4);
    assert_eq!(messages.last().unwrap()["content"], "Indeed.");
}

/// 19 Dec 2026: the Voice PE stopped its own announcement of a finished timer after 0 bytes.
#[test]
fn a_timer_is_announced_where_answers_play_and_not_heard_back_as_a_request() {
    let mut dialog = Dialog::new(None);
    dialog.worker.announce("Your 5 minute timer is done.", Vec::new(), Lang::English);
    let mut on = None;
    while let Ok(event) = dialog.events.try_recv() {
        if let AssistantEvent::Announcement { on: played_on, .. } = event {
            on = Some(played_on);
        }
    }
    assert_eq!(on, Some(AnnounceOn::AnswerPlayer));
    // The device hears the other speaker: without the name in a follow-up window, its own words.
    dialog.worker.conversation.follow_up_until = Some(Instant::now() + Duration::from_secs(5));
    assert_eq!(dialog.say("Your 5 minute timer is done."), None);
}

/// Whisper for hearing again: it always hears `0`, and counts how often it was asked.
struct HearsAgain(String, Arc<std::sync::atomic::AtomicUsize>);

impl voice_assistant::norwegian::HearIn for HearsAgain {
    fn hear_in(&self, _: &[i16], _: &str) -> String {
        self.1.fetch_add(1, Relaxed);
        self.0.clone()
    }
}

impl Dialog {
    /// Hearing again on, with Whisper hearing `text` in anything; how often it was asked.
    fn hearing_again(&mut self, text: &str) -> Arc<std::sync::atomic::AtomicUsize> {
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        self.worker.config.hear_again = true;
        self.worker.config.whisper = Some(Box::new(HearsAgain(text.into(), asked.clone())));
        asked
    }

    /// `text` heard with its audio, which hearing again needs; the request as the worker took it,
    /// and the answer spoken.
    fn say_aloud(&mut self, text: &str) -> (Option<String>, Option<String>) {
        let heard = [Transcript { lang: Lang::English, text: text.to_owned(), score: 0.0 }];
        let now = Instant::now();
        self.worker.heard(&heard, &[0; 2400], now, now, false);
        let (mut request, mut answers) = (None, Vec::new());
        while let Ok(event) = self.events.try_recv() {
            match event {
                AssistantEvent::Heard { text, .. } => request = Some(text),
                AssistantEvent::Answer { text } => answers.push(text),
                _ => {}
            }
        }
        (request, (!answers.is_empty()).then(|| answers.join(" ")))
    }
}

/// 13-20 Dec 2026: across the room the listener heard "Good night" as "You might." and "I'm leaving"
/// as "I'm a leave with you.", and the chat model answered those words.
#[test]
fn a_request_heard_wrong_is_heard_again_and_acted_on() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let asked = dialog.hearing_again("Good night.");
    assert_eq!(dialog.say_aloud("Jarvis, you might.").0.as_deref(), Some("Good night."));
    assert_eq!(asked.load(Relaxed), 1);
    let mut dialog = Dialog::new(Some(&ha));
    dialog.hearing_again("I'm leaving.");
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: Some(true) });
    assert_eq!(dialog.say_aloud("I'm a leave with you.").0.as_deref(), Some("I'm leaving."));
    // A scrap after the wake word is no request, unless it is one heard again: "Stop!" came out "Um".
    let mut dialog = Dialog::new(Some(&ha));
    dialog.hearing_again("Stop!");
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: Some(true) });
    assert_eq!(dialog.say_aloud("Um").0.as_deref(), Some("Stop!"));
}

#[test]
fn words_two_listeners_hear_differently_are_not_caught() {
    for (whisper, heard) in [("Horses!", "Jarvis, push and bats."), ("(dog barking)", "Jarvis, take my phone.")] {
        let mut dialog = Dialog::new(None);
        dialog.hearing_again(whisper);
        assert_eq!(dialog.say_aloud(heard).1.as_deref(), Some("Sorry, I didn't get that."), "{heard}");
    }
    // The same words heard by both: as before.
    let mut before = Dialog::new(None);
    let mut dialog = Dialog::new(None);
    dialog.hearing_again("Have you missed me?");
    let answer = dialog.say_aloud("Jarvis, have you missed me?").1;
    assert_ne!(answer.as_deref(), Some("Sorry, I didn't get that."));
    assert_eq!(answer, before.say_aloud("Jarvis, have you missed me?").1);
}

#[test]
fn only_unclear_short_words_said_to_the_assistant_are_heard_again() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    let asked = dialog.hearing_again("Good night.");
    // Known, the room's words without the name, a long sentence, and an answer a question waits for.
    dialog.say_aloud("Jarvis, what time is it");
    dialog.say_aloud("you might");
    dialog.say_aloud("Jarvis, the camp wins this challenge but immediately Bobby starts arguing");
    assert_eq!(dialog.say_aloud("Jarvis, turn on the lights").1.as_deref(), Some("Which room?"));
    dialog.say_aloud("Jarvis, the den");
    assert_eq!(asked.load(Relaxed), 0);
    // Off: never asked.
    let mut dialog = Dialog::new(Some(&ha));
    let asked = dialog.hearing_again("Good night.");
    dialog.worker.config.hear_again = false;
    assert_eq!(dialog.say_aloud("Jarvis, you might.").0.as_deref(), Some("you might."));
    assert_eq!(asked.load(Relaxed), 0);
}

#[test]
fn a_weather_place_heard_wrong_is_heard_again() {
    // The request as taken, not answered: the test has no weather to fetch.
    let request = |whisper: &str| {
        let mut dialog = Dialog::new(None);
        dialog.hearing_again(whisper);
        dialog.worker.hear_again("what is the weather at sign?".into(), &[0; 2400], Lang::English, true).request
    };
    assert_eq!(request("What is the weather outside?"), "What is the weather outside?");
    // A place heard as another request, or not heard at all, keeps the place.
    assert_eq!(request("Turn on the lights."), "what is the weather at sign?");
    assert_eq!(request("[INAUDIBLE]"), "what is the weather at sign?");
}

#[test]
fn whisper_is_not_asked_after_a_wake_whose_name_check_said_nothing() {
    let mut dialog = Dialog::new(None);
    let asked = dialog.hearing_again("Good night.");
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: None });
    dialog.say_aloud("you might");
    assert_eq!(asked.load(Relaxed), 0);
}

/// The answer's own "Good night, sir." garbled by the listener and heard right by Whisper is still
/// the answer, not the bedtime routine.
#[test]
fn its_own_answer_heard_again_is_no_request() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    dialog.hearing_again("Good night, sir.");
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: Some(true) });
    dialog.worker.said.push_back((Instant::now(), "Sleep well. Good night, sir.".into()));
    assert_eq!(dialog.say_aloud("You might, sir."), (None, None));
    assert!(ha.take_calls().is_empty());
}

/// Speech that a speech cache would keep: every sentence not spoken live.
struct Keeps(Arc<Mutex<Vec<String>>>);

impl Tts for Keeps {
    fn speak(&mut self, text: &str, _: Lang, _: &mut dyn FnMut(&[i16])) -> anyhow::Result<()> {
        self.0.lock().unwrap().push(text.to_owned());
        Ok(())
    }

    fn speak_live(&mut self, _: &str, _: Lang, _: &mut dyn FnMut(&[i16])) -> anyhow::Result<()> {
        Ok(())
    }
}

/// 19 Dec 2026: "What?" after an odd answer went to the chat model and got another odd one.
#[test]
fn what_says_the_last_answer_again() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, what did you say?")), "I haven't said anything lately.");
    let answer = said(dialog.say("Jarvis, turn on the kitchen lights"));
    assert_eq!(answer, "Okay, the kitchen lights are on.");
    ha.take_calls();
    // In the follow-up window, without the name; nothing is switched again.
    assert_eq!(said(dialog.say("What?")), answer);
    assert!(ha.take_calls().is_empty());
    // The TV saying it again in the window: once is enough.
    assert_eq!(dialog.say("What?"), None);
    assert_eq!(said(dialog.say("Jarvis, say that again please")), answer);
    // After a wake word without the name it is the TV.
    dialog.worker.conversation.wake = Some(Wake { at: Instant::now(), named: Some(false) });
    assert_eq!(dialog.say("What?"), None);
}

/// "What?" is the likeliest reply to a question not heard: the question still waits after it.
#[test]
fn what_after_a_question_asks_it_again_and_it_still_waits() {
    let ha = FakeHa::new();
    let mut dialog = Dialog::new(Some(&ha));
    assert_eq!(said(dialog.say("Jarvis, turn on the lights")), "Which room?");
    assert_eq!(said(dialog.say("What?")), "Which room?");
    assert_eq!(said(dialog.say("the kitchen")), "Okay, the kitchen lights are on.");
    assert_eq!(ha.take_calls(), [r#"light.turn_on {"entity_id":["light.kitchen"]}"#]);
}

/// A follow-on goes on from the request before "What?", not from "What?".
#[test]
fn what_keeps_the_topic_a_follow_on_goes_on_from() {
    let mut dialog = Dialog::new(None);
    said(dialog.say("Jarvis, set a timer for 5 minutes"));
    said(dialog.say("What?"));
    let second = said(dialog.say("Jarvis, and another for 10 minutes"));
    assert!(second.contains("10 minutes"), "{second}");
}

/// The last answer may be a look-up, a note or the chat model's: said again, none of it is kept.
#[test]
fn an_answer_said_again_is_not_kept_by_the_speech_cache() {
    let mut dialog = Dialog::new(None);
    let kept = Arc::new(Mutex::new(Vec::new()));
    dialog.worker.tts = Box::new(Keeps(kept.clone()));
    dialog.worker.last_answer = Some((Instant::now(), "Your bike is in the shed.".into()));
    dialog.worker.conversation.last_talk = Some(Instant::now());
    assert_eq!(said(dialog.say("Jarvis, come again?")), "Your bike is in the shed.");
    assert!(kept.lock().unwrap().is_empty(), "{kept:?}");
    // A chat goes on after it.
    assert!(dialog.worker.conversation.last_talk.is_some());
}
