//! Wake words: whether the name was in them, and the reply when what follows is not understood.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant};

use tracing::{info, warn};
use voice_assistant::dialog::WakeWord;
use voice_assistant::lang::Lang;
use voice_assistant::norwegian::HearIn;
use voice_assistant::voice_gender::Gender;
use voice_assistant::whisper::Transcribe;
use voice_proto::SAMPLE_RATE;

use crate::activity::Outcome;
use crate::unhandled::Reason;

use super::follow_up::{a_fragment, sounds_like_a_request};
use super::hush::Hushed;
use super::{AssistantEvent, Job, Wake, Worker, FOLLOW_UP};

/// A short utterance that starts this soon after a device's wake word holds the end of the wake
/// word ("Oh", "What?"), not the request. A longer one is the name and the request in one breath.
const WAKE_TAIL: Duration = Duration::from_millis(500);
const WAKE_TAIL_LONGEST: Duration = Duration::from_millis(1600);

/// Unrecognised speech after a wake longer than this many words gets no "didn't catch that".
const LONGEST_REQUEST_WORDS: usize = 12;

/// The longest the worker waits for a name check it needs: a check that hangs must not hold up the
/// conversation. One takes about 0.25 s at six threads on the cluster.
const NAME_WAIT: Duration = Duration::from_secs(3);

/// How long after an answer was cut for the wake word a stop said alone still ends the
/// conversation: the device listens 10 s for the request.
const STOP_AFTER_CUT: Duration = Duration::from_secs(10);

/// What a wake word tells of the assistant's name being said.
pub(super) enum WakeName {
    /// The device's own wake word: no audio.
    Unknown,
    /// The engine's, with its audio (24 kHz) to check.
    Check(Vec<i16>),
    /// A near miss already checked: the name was in it.
    Heard,
}

/// What a name check heard in a satellite's near miss of the wake word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NameHeard {
    pub named: bool,
    /// A stop came with the name ("Jarvis, stop"): over an answer it ends the conversation.
    pub stop: bool,
}

/// Where a name check's result goes.
pub(super) enum NameReply {
    /// The worker's own wake: it takes the result when a reply or the music needs it.
    Wake(mpsc::Sender<Option<bool>>),
    /// A satellite's near miss of the wake word.
    Satellite(tokio::sync::oneshot::Sender<Option<NameHeard>>),
}

/// The name check with a model of its own, on a thread of its own. On the worker thread it held up
/// the request's draft by about a quarter of a second (Loki, Nov 2026: p50 248 ms, p90 315 ms).
#[derive(Clone)]
pub(super) struct NameChecker {
    checks: mpsc::Sender<(Vec<i16>, NameReply)>,
}

impl NameChecker {
    /// `jobs` gets a [`Job::NameChecked`] after each wake's result, so the worker pauses the music
    /// without waiting for the request.
    /// `again`: `wake-check-again`'s Whisper, on this thread too.
    pub(super) fn spawn(
        mut listener: Box<dyn Transcribe>,
        again: Option<Box<dyn HearIn>>,
        wake: WakeWord,
        jobs: mpsc::Sender<Job>,
    ) -> std::io::Result<Self> {
        let (checks, received) = mpsc::channel::<(Vec<i16>, NameReply)>();
        std::thread::Builder::new().name("name-check".into()).spawn(move || {
            for (audio, reply) in received {
                // A near miss the satellite stopped waiting for: it timed out, or a wake followed.
                if matches!(&reply, NameReply::Satellite(result) if result.is_closed()) {
                    continue;
                }
                let heard = name_in(listener.as_mut(), again.as_deref(), &wake, &audio);
                match reply {
                    NameReply::Wake(result) => {
                        let _ = result.send(heard.map(|h| h.named));
                        let _ = jobs.send(Job::NameChecked);
                    }
                    NameReply::Satellite(result) => {
                        let _ = result.send(heard);
                    }
                }
            }
        })?;
        Ok(Self { checks })
    }

    pub(super) fn check(&self, audio: Vec<i16>, reply: NameReply) {
        if self.checks.send((audio, reply)).is_err() {
            warn!("the name check thread has stopped");
        }
    }
}

/// Whether a wake word's audio holds the assistant's name; `None` when it could not be transcribed.
/// With `again` (Whisper), audio whose text has no name is heard a second time: the two listeners
/// name different wake words ("Page orders." is "Hey, Jarvis." to Whisper), and together 166 of 591
/// recordings against 156 for Parakeet alone (docs/benchmarks.md).
pub(super) fn name_in(
    transcriber: &mut dyn Transcribe,
    again: Option<&dyn HearIn>,
    wake: &WakeWord,
    audio: &[i16],
) -> Option<NameHeard> {
    let start = Instant::now();
    let heard = match transcriber.transcribe(audio) {
        Ok(candidates) => candidates.into_iter().next().map(|c| c.text).unwrap_or_default(),
        Err(error) => {
            warn!(%error, "could not transcribe the wake word");
            return None;
        }
    };
    let took = start.elapsed();
    if wake.in_wake_word(&heard) {
        info!(heard, named = true, ?took, "wake word check");
        return Some(NameHeard { named: true, stop: wake.stop_with_name(&heard) });
    }
    let Some(again) = again else {
        info!(heard, named = false, ?took, "wake word check");
        return Some(NameHeard { named: false, stop: false });
    };
    let start = Instant::now();
    let again = again.hear_in(audio, "en");
    let named = wake.in_wake_word_as_written(&again);
    info!(heard, again, named, ?took, took_again = ?start.elapsed(), "wake word check");
    Some(NameHeard { named, stop: named && wake.stop_with_name(&again) })
}

impl Worker {
    /// A satellite woke, at `at`: listen for the request.
    pub(super) fn woken(&mut self, at: Instant, wake: WakeName) {
        info!("device wake word");
        self.conversation.wake = Some(Wake { at, named: None });
        // A new request: an earlier draft's utterance, if its end was lost, is over.
        self.conversation.answered_draft = None;
        // Until the wake word's voice is told (`Job::Voice`), which follows at once.
        self.address(None);
        self.conversation.follow_up_until = Some(Instant::now() + FOLLOW_UP);
        self.emit(AssistantEvent::Listening);
        // A check still out from an earlier wake is for a run that is over.
        self.wake_check = None;
        match wake {
            WakeName::Unknown => self.hush_if_named(),
            // The music waits for the check's result.
            WakeName::Check(audio) => self.check_wake(audio),
            WakeName::Heard => {
                self.conversation.set_wake_named(Some(true));
                self.hush_if_named();
            }
        }
    }

    /// A wake word heard by the engine: its name check starts. Checked while the request is still
    /// being said: done when a reply needs it, it held up "didn't catch that" by a quarter of a
    /// second on the cluster.
    fn check_wake(&mut self, audio: Vec<i16>) {
        match &self.name_checker {
            Some(checker) => {
                let (result, check) = mpsc::channel();
                checker.check(audio, NameReply::Wake(result));
                self.wake_check = Some(check);
            }
            None => {
                let again = self.config.wake_check_again.as_deref();
                let named = name_in(self.transcriber.as_mut(), again, &self.config.wake, &audio).map(|h| h.named);
                self.conversation.set_wake_named(named);
                self.hush_if_named();
            }
        }
    }

    /// Stop said over the answer, or the button: the answer has stopped (`interrupted`), and
    /// nothing waits for a reply. A chat starts afresh after it, since it was the chat that ran on.
    pub(super) fn stopped(&mut self, by: &str) {
        // `interrupted` stays set: the processor may not have dropped the answer's queued audio
        // yet. The next answer clears it.
        info!(by, "answer stopped");
        self.stop_draft_run();
        self.forget_questions();
        self.conversation.restart();
        self.wake_check = None;
        self.unhush();
    }

    /// A stop phrase alone ("Stop.", "Be quiet.") right after an answer was cut for the wake word:
    /// said to the answer, so not "stop the music" even when music plays.
    pub(super) fn stop_after_cut(&self, request: &str) -> bool {
        self.answer_cut.is_some_and(|at| at.elapsed() < STOP_AFTER_CUT) && voice_assistant::dialog::is_stop(request)
    }

    /// A satellite's near miss: answered from the name check's thread when there is one.
    pub(super) fn check_name(&mut self, audio: Vec<i16>, reply: tokio::sync::oneshot::Sender<Option<NameHeard>>) {
        match &self.name_checker {
            Some(checker) => checker.check(audio, NameReply::Satellite(reply)),
            // A near miss the satellite stopped waiting for (it timed out, or a wake followed) would
            // hold up the next request by a check, Whisper's included.
            None if reply.is_closed() => info!("name check no longer awaited"),
            None => {
                let again = self.config.wake_check_again.as_deref();
                let _ = reply.send(name_in(self.transcriber.as_mut(), again, &self.config.wake, &audio));
            }
        }
    }

    /// Takes the wake's name check into its `Wake` when it is done, or with `wait`, waits for it:
    /// the reply to the request and the music need it.
    pub(super) fn take_wake_name(&mut self, wait: bool) {
        let Some(check) = &self.wake_check else { return };
        let named = match check.try_recv() {
            Ok(named) => named,
            Err(TryRecvError::Empty) if !wait => return,
            Err(TryRecvError::Empty) => {
                let start = Instant::now();
                let named = match check.recv_timeout(NAME_WAIT) {
                    Ok(named) => named,
                    Err(RecvTimeoutError::Timeout) => {
                        warn!("the wake word check took too long");
                        None
                    }
                    Err(RecvTimeoutError::Disconnected) => None,
                };
                info!(waited = ?start.elapsed(), "waited for the wake word check");
                named
            }
            Err(TryRecvError::Disconnected) => None,
        };
        self.wake_check = None;
        self.conversation.set_wake_named(named);
        self.hush_if_named();
    }

    /// Most wakes without the name are the TV or the room (Loki, 24-31 Oct: about 48 of 58), and
    /// pausing paused the TV under them. A real one still acts, over the music.
    fn hush_if_named(&mut self) {
        if self.conversation.unnamed() {
            info!("no name in the wake word: the music plays on");
        } else {
            self.hush();
        }
    }

    /// A device woke on its wake word and the request was not understood: say so, once, rather
    /// than end the run in silence, which sounds as if the device never woke.
    pub(super) fn not_understood(&mut self, text: &str, audio: &[i16], ended: Instant, lang: Lang, start: Instant) {
        let Some(woken) = self.conversation.wake.as_ref().map(|wake| wake.at) else {
            if self.conversation.follow_up() {
                self.unhandled(Reason::FollowUpIgnored, text, None);
            }
            return;
        };
        let length = Duration::from_secs_f32(audio.len() as f32 / SAMPLE_RATE as f32);
        let began = ended.checked_sub(length);
        if length < WAKE_TAIL_LONGEST && began.is_none_or(|began| began < woken + WAKE_TAIL) {
            return;
        }
        // A breath or a scrap after the wake word: the device still listens for the request.
        if a_fragment(text) {
            info!(text, "a fragment; no reply");
            return;
        }
        // A long stretch of words after a wake is the TV or a conversation, not a request: no reply
        // over it.
        if text.split_whitespace().count() > LONGEST_REQUEST_WORDS {
            info!(text, "too long for a request; no reply");
            self.unhandled(Reason::NotUnderstood, text, None);
            return;
        }
        // "I'm not a fan of the music video.": the TV or the room after a false wake. A reply over
        // it is worse than none; a real request said wrong is said again. Whether the name was in
        // the wake word tells best. It is no gate for requests: it misses the name in about one
        // real wake in twenty.
        // A name heard earns one reply only. A name not heard stays for the whole run: taken, the
        // run read as named, and the TV's next words went to the chat model (23 and 24 Nov).
        let named = self.conversation.wake.as_mut().and_then(|wake| match wake.named {
            Some(true) => wake.named.take(),
            named => named,
        });
        let addressed = match named {
            Some(named) => named,
            None => sounds_like_a_request(text),
        };
        if !addressed {
            info!(text, "not a request; no reply");
            self.unhandled(Reason::NotUnderstood, text, None);
            return;
        }
        info!(text, "not understood after the wake word");
        let answer = if lang == Lang::Norwegian {
            "Beklager, det fikk jeg ikke med meg."
        } else {
            "Sorry, I didn't catch that."
        };
        self.unhandled(Reason::NotUnderstood, text, Some(answer));
        self.turn = Some(self.turn_for(text, Some(answer.to_owned()), Outcome::NotUnderstood, start));
        self.busy.store(true, Relaxed);
        self.emit(AssistantEvent::Heard { text: text.to_owned(), words: true });
        // The music stays paused for a second try; it plays on if none comes.
        let hushed = self.conversation.hushed.take();
        self.say(answer.to_owned(), lang, start);
        self.conversation.hushed = hushed.map(|h| Hushed { last_heard: Instant::now(), ..h });
    }

    /// Whom the next answers address, by how the wake word's voice sounded. Follow-ups keep it.
    pub(super) fn address(&mut self, gender: Option<Gender>) {
        let (Some(persona), Some(female)) = (&mut self.persona, &self.config.honorific_female) else { return };
        if self.config.voice_gender.is_none() {
            return;
        }
        let male = self.config.honorific.as_deref().unwrap_or_default();
        persona.address(match gender {
            Some(Gender::Male) => male,
            Some(Gender::Female) => female,
            None => "",
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::sync::broadcast;
    use voice_assistant::whisper::Transcript;

    use super::*;

    /// How long the fake name check takes: longer than any step the tests time.
    const CHECK: Duration = Duration::from_millis(400);

    /// The name check's model: slow, and it hears `text`. Notes when it is done.
    struct SlowName {
        text: &'static str,
        done: Arc<Mutex<Option<Instant>>>,
    }

    impl Transcribe for SlowName {
        fn transcribe(&mut self, _: &[i16]) -> anyhow::Result<Vec<Transcript>> {
            std::thread::sleep(CHECK);
            *self.done.lock().unwrap() = Some(Instant::now());
            Ok(vec![Transcript { lang: Lang::English, text: self.text.into(), score: 0.0 }])
        }
    }

    /// The request's listener: fast, and it hears a request no rule knows. Notes when it is done.
    struct Ear {
        done: Arc<Mutex<Option<Instant>>>,
    }

    impl Transcribe for Ear {
        fn transcribe(&mut self, _: &[i16]) -> anyhow::Result<Vec<Transcript>> {
            *self.done.lock().unwrap() = Some(Instant::now());
            Ok(vec![Transcript { lang: Lang::English, text: "florp the wibble".into(), score: 0.0 }])
        }
    }

    struct Woken {
        worker: Worker,
        events: broadcast::Receiver<AssistantEvent>,
        _reply: rtrb::Consumer<i16>,
        checked: Arc<Mutex<Option<Instant>>>,
        transcribed: Arc<Mutex<Option<Instant>>>,
    }

    /// A test worker whose name check hears `heard`, on the check's own thread.
    fn woken(heard: &'static str) -> Woken {
        let (mut worker, events, reply) = Worker::for_test(None);
        let (checked, transcribed) = (Arc::default(), Arc::default());
        let (jobs, _) = mpsc::channel();
        let name = SlowName { text: heard, done: Arc::clone(&checked) };
        worker.name_checker = Some(NameChecker::spawn(Box::new(name), None, worker.config.wake.clone(), jobs).unwrap());
        worker.transcriber = Box::new(Ear { done: Arc::clone(&transcribed) });
        Woken { worker, events, _reply: reply, checked, transcribed }
    }

    impl Woken {
        fn answers(&mut self) -> Vec<String> {
            let mut answers = Vec::new();
            while let Ok(event) = self.events.try_recv() {
                if let AssistantEvent::Answer { text } = event {
                    answers.push(text);
                }
            }
            answers
        }
    }

    /// A second of the wake word's audio.
    fn wake_audio() -> WakeName {
        WakeName::Check(vec![0; SAMPLE_RATE as usize])
    }

    /// Two seconds of speech: a request, not the end of the wake word.
    fn request() -> Vec<i16> {
        vec![0; 2 * SAMPLE_RATE as usize]
    }

    #[test]
    fn a_draft_is_transcribed_while_the_name_is_checked() {
        let mut woken = woken("hey jarvis");
        let start = Instant::now();
        woken.worker.woken(start, wake_audio());
        assert!(start.elapsed() < CHECK / 4, "the wake waited {:?} for its check", start.elapsed());
        woken.worker.transcribe_draft(request());
        let transcribed = woken.transcribed.lock().unwrap().expect("the draft was transcribed");
        assert!(transcribed - start < CHECK / 4, "the draft waited {:?}", transcribed - start);
        assert!(woken.checked.lock().unwrap().is_none(), "the check was done before the draft");
        assert!(woken.worker.wake_check.is_some());
    }

    #[test]
    fn an_unknown_request_after_the_name_waits_for_the_check_and_is_answered() {
        let mut woken = woken("hey jarvis");
        woken.worker.woken(Instant::now() - Duration::from_secs(3), wake_audio());
        woken.worker.utterance(&request(), Instant::now());
        assert!(woken.checked.lock().unwrap().is_some());
        assert_eq!(woken.answers(), ["Sorry, I didn't catch that."]);
        assert!(woken.worker.wake_check.is_none());
    }

    #[test]
    fn an_unknown_request_after_a_wake_without_the_name_gets_no_reply() {
        let mut woken = woken("hey travis");
        woken.worker.woken(Instant::now() - Duration::from_secs(3), wake_audio());
        woken.worker.utterance(&request(), Instant::now());
        assert!(woken.checked.lock().unwrap().is_some());
        assert!(woken.answers().is_empty());
    }

    #[test]
    fn a_check_is_taken_once_it_is_done() {
        let mut woken = woken("hey jarvis");
        woken.worker.woken(Instant::now(), wake_audio());
        woken.worker.take_wake_name(false);
        assert_eq!(woken.worker.conversation.wake_named(), None, "taken before it was done");
        std::thread::sleep(CHECK + Duration::from_millis(100));
        woken.worker.take_wake_name(false);
        assert_eq!(woken.worker.conversation.wake_named(), Some(true));
        assert!(woken.worker.wake_check.is_none());
    }

    #[test]
    fn a_new_wake_drops_the_last_ones_check() {
        let mut woken = woken("hey travis");
        woken.worker.woken(Instant::now(), wake_audio());
        woken.worker.woken(Instant::now(), WakeName::Heard);
        std::thread::sleep(CHECK + Duration::from_millis(100));
        woken.worker.take_wake_name(true);
        assert_eq!(woken.worker.conversation.wake_named(), Some(true));
    }

    #[test]
    fn a_near_miss_is_checked_off_the_worker_thread() {
        let mut woken = woken("hey jarvis");
        let (reply, answer) = tokio::sync::oneshot::channel();
        let start = Instant::now();
        woken.worker.check_name(vec![0; SAMPLE_RATE as usize], reply);
        assert!(start.elapsed() < CHECK / 4);
        assert_eq!(answer.blocking_recv(), Ok(Some(NameHeard { named: true, stop: false })));
    }

    /// `wake-check-again`'s Whisper: hears `0` in anything, and counts how often it was asked.
    struct Again(&'static str, Arc<Mutex<usize>>);

    impl HearIn for Again {
        fn hear_in(&self, _: &[i16], language: &str) -> String {
            assert_eq!(language, "en");
            *self.1.lock().unwrap() += 1;
            self.0.into()
        }
    }

    /// The name check's model hearing `text` at once.
    struct Hears(&'static str);

    impl Transcribe for Hears {
        fn transcribe(&mut self, _: &[i16]) -> anyhow::Result<Vec<Transcript>> {
            Ok(vec![Transcript { lang: Lang::English, text: self.0.into(), score: 0.0 }])
        }
    }

    /// 15 Dec 19:25: Parakeet heard "Page orders.", Whisper "Hey, Jarvis.". Whisper is asked only
    /// when Parakeet's text has no name.
    #[test]
    fn a_wake_word_without_the_name_is_heard_again() {
        let wake = WakeWord::new("Jarvis");
        let check = |parakeet: &'static str, whisper: &'static str| {
            let asked = Arc::new(Mutex::new(0));
            let again = Again(whisper, Arc::clone(&asked));
            let heard = name_in(&mut Hears(parakeet), Some(&again), &wake, &[0; 4000]);
            let asked = *asked.lock().unwrap();
            (heard, asked)
        };
        let named = |stop| Some(NameHeard { named: true, stop });
        assert_eq!(check("Page orders.", "Hey, Jarvis."), (named(false), 1));
        assert_eq!(check("The HR is stopped.", "Hey Jarvis stop!"), (named(true), 1));
        assert_eq!(check("Hey Jarvis.", "Hey Jarvis."), (named(false), 0));
        assert_eq!(check("Things prompted.", "[BLANK_AUDIO]"), (Some(NameHeard { named: false, stop: false }), 1));
        // To Whisper, "Hey, Jerry!" is the TV calling someone.
        assert_eq!(check("Things prompted.", "Hey, Jerry!"), (Some(NameHeard { named: false, stop: false }), 1));
        // Off: Parakeet's word only.
        let heard = name_in(&mut Hears("Page orders."), None, &wake, &[0; 4000]);
        assert_eq!(heard, Some(NameHeard { named: false, stop: false }));
    }

    /// Without a name check thread (the cluster: the listener is the name check's model), the
    /// worker hears it again itself.
    #[test]
    fn the_worker_hears_a_wake_word_again_without_a_name_check_thread() {
        let (mut worker, _events, _reply) = Worker::for_test(None);
        worker.transcriber = Box::new(Hears("Pedro is."));
        let asked = Arc::new(Mutex::new(0));
        worker.config.wake_check_again = Some(Box::new(Again("Hey, Jarvis.", Arc::clone(&asked))));
        worker.woken(Instant::now(), wake_audio());
        assert_eq!(worker.conversation.wake_named(), Some(true));
        let (reply, answer) = tokio::sync::oneshot::channel();
        worker.check_name(vec![0; SAMPLE_RATE as usize], reply);
        assert_eq!(answer.blocking_recv(), Ok(Some(NameHeard { named: true, stop: false })));
        assert_eq!(*asked.lock().unwrap(), 2);
        // A near miss the satellite stopped waiting for costs the worker nothing.
        let (reply, answer) = tokio::sync::oneshot::channel();
        drop(answer);
        worker.check_name(vec![0; SAMPLE_RATE as usize], reply);
        assert_eq!(*asked.lock().unwrap(), 2);
    }

    /// On the name check's own thread, Whisper goes with Parakeet.
    #[test]
    fn the_name_check_thread_hears_a_wake_word_again() {
        let (worker, _events, _reply) = Worker::for_test(None);
        let ((jobs, _), (jobs2, _)) = (mpsc::channel(), mpsc::channel());
        let asked = Arc::new(Mutex::new(0));
        let again = Box::new(Again("Hey Jarvis!", Arc::clone(&asked)));
        let checker =
            NameChecker::spawn(Box::new(Hears("Hey Jarvin.")), Some(again), worker.config.wake.clone(), jobs).unwrap();
        let (reply, answer) = tokio::sync::oneshot::channel();
        checker.check(vec![0; 4000], NameReply::Satellite(reply));
        assert_eq!(answer.blocking_recv(), Ok(Some(NameHeard { named: true, stop: false })));
        assert_eq!(*asked.lock().unwrap(), 0, "\"Hey Jarvin.\" is near the name: Whisper is not asked");
        let asked = Arc::new(Mutex::new(0));
        let again = Box::new(Again("Hey, Jarvis.", Arc::clone(&asked)));
        let checker =
            NameChecker::spawn(Box::new(Hears("Page orders.")), Some(again), worker.config.wake.clone(), jobs2)
                .unwrap();
        let (reply, answer) = tokio::sync::oneshot::channel();
        checker.check(vec![0; 4000], NameReply::Satellite(reply));
        assert_eq!(answer.blocking_recv(), Ok(Some(NameHeard { named: true, stop: false })));
        assert_eq!(*asked.lock().unwrap(), 1);
        // One the satellite stopped waiting for is not checked.
        let (reply, answer) = tokio::sync::oneshot::channel();
        drop(answer);
        checker.check(vec![0; 4000], NameReply::Satellite(reply));
        let (reply, answer) = tokio::sync::oneshot::channel();
        checker.check(vec![0; 4000], NameReply::Satellite(reply));
        answer.blocking_recv().unwrap();
        assert_eq!(*asked.lock().unwrap(), 2);
    }
}
