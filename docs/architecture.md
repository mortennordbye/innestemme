# How it works

One process, `voice-engine --processor assistant`, holds a voice satellite (or the Mac's microphone through
`voice-client`), listens, decides and speaks. Nothing leaves the house except the lookups a skill makes (Yr,
Entur, Wikipedia, news feeds, electricity prices).

## A request, step by step

As deployed: a Home Assistant Voice PE in the living room, answers on a Sonos.

| Step | Where | Time |
|---|---|---|
| 1. The Voice PE streams its microphone all the time (16 kHz) | `firmware/`, `voice-esphome` | |
| 2. openWakeWord scores the stream; "Hey Jarvis" above `wake-threshold` starts a request, a lower score from `wake-check-from` only when Parakeet hears the name | `voice-assistant/src/wakeword.rs` | about 1 ms per 80 ms of audio |
| 3. Parakeet TDT 0.6B checks the wake word's audio for the name, on a thread of its own, while the request is said and transcribed; music in the room is paused once it finds the name (queued, see below) | `assistant/wake.rs` `NameChecker`, `assistant/hush.rs` `hush` | about 0.12 s at 4 threads on an M4 Pro |
| 4. An energy detector cuts the request: a draft after 0.24 s of quiet, the end after 0.64 s | `voice-assistant/src/vad.rs` | 0.24 or 0.64 s |
| 5. Parakeet TDT 110M (int8, sherpa-onnx) transcribes the draft while the pause goes on | `parakeet.rs` | about 18 ms per second of audio on an M4 Pro |
| 6. The rules parse it into an intent; a complete request acts on the draft at once, 0.4 s before the end: switches with what they switch said last, a level or colour, the time, stop, pause and next, the volume, what plays, the TV (on, off, mute, volume, status, showing a screen), a room's temperature, who is home, the shopping list read out, leaks, the house status, the guest Wi-Fi, the news, the routines and small talk. Requests that may go on ("... in the kitchen", "... tomorrow", "... in Oslo", "... and eggs") wait for the end | `intent/`, `Intent::meta` `complete_at_once` | under 1 ms |
| 7. The skill runs and words the answer; Home Assistant writes go to a queue | `assistant/`, `ha.rs`, skill modules | 0-50 ms for most |
| 8. The persona styles it ("Very good, sir.", or "ma'am" for a female voice with `honorific-female`) | `persona.rs`, `voice_gender.rs` | |
| 9. Each sentence comes from the speech cache, or from Kokoro | `speech_cache.rs`, `kokoro.rs` | 0 ms cached, 1-3 s on the cluster otherwise |
| 10. Home Assistant announces the answer's URL on the Sonos, which streams it as it grows. The announce goes out when the request is heard (step 6), so the call and the Sonos fetch run while steps 7-9 word and speak the answer | `satellite.rs` | 0.46 s median (0.68 s p90) from the announce until it sounds, now mostly hidden behind steps 7-9 |

The announce waits for the words when the worker says (`Heard` `words: false`) that the request may end without
them: the music stops, the next song starts, "never mind", a sum that does not add up, or a request no rule takes
and no lead-in opens (a language model may ignore it). An announce ducks the music on the Sonos. A request announced early that still ends
without words, or gets none within 3 s, plays 0.3 s of silence instead; words after that are announced on their own.

So a cached answer is heard about 0.65 s after the end of a command that acts on its draft, and about 1.05 s
after one that waits out the full pause; the early announce takes up to the time steps 7-9 need off that.
`docs/benchmarks.md` has the measurements.

A request acted on from its draft is answered once. A later draft of the same speech with the same words (the
name taken off), after a sound broke the pause, is not acted on, and the end of the utterance that follows it is
the same request too. A later draft with more words waits for the end, which answers it.

## The parts

**Listener.** `listener: parakeet` (English) in the cluster. `listener: whisper` (the default) is the only one that
understands Norwegian: `openai/whisper-tiny` picks the language, `NbAiLab/nb-whisper-base` transcribes. Both are
called once per utterance the energy detector cuts. Parakeet's model is the 110M (`parakeet-repo: parakeet-110m`,
fetched from the sherpa-onnx release); the name check on a wake word uses the slower 0.6B v2
(`parakeet-wake-repo`), which hears the name more often. It runs on a thread of its own with `wake-check-threads` (4)
of the compute threads, so the listener does not wait for it. The music pauses only once the check is done, so it
keeps most of the cores; on the cluster's 6, 2 stay free for the request's draft. The wake word is either openWakeWord in the engine
(`wake-model`, on a satellite's continuous stream) or the name at the start of the transcript ("Homie, what's the
weather?"), with known misspellings (`dialog.rs`). In a wake word's own audio the name check also takes a word near
Jarvis (the only name with recordings to set the bounds by): right after a call ("hey", "hi", "hello"), one that
starts with its sound and is at least half like it ("Hey Jarmas.", "Hey Jerus."); anywhere, one that is close to it.
With `wake-check-again`, a wake word whose text has no name is heard again by Whisper tiny.en (`wake-check-again-model`)
in English, on the name check's thread, or on the worker's when the listener is the name check's model (the cluster);
its text counts the same way ("Page orders." is "Hey, Jarvis." to it). The log line `wake word check` then has both
texts and both times, and `wake word check again warmed up` the time of one check at startup.

**Hearing again.** With `hear-again`, an English request said to the assistant (its name in the words, a wake word
whose name check said yes, or a reply in a chat) of at most 8 words and 5 s that the rules do not know, or a weather
request with a place, is heard again by Whisper small in English: the int8 sherpa-onnx model `norwegian-groceries` loads, told the language
per call (`assistant/hear_again.rs`). Its words win when they are a known request ("You might." was "Good night.",
"Place a music." was "Play some music."). When they are not, and the two texts differ (letters less than half
alike) or Whisper writes only its marks for sounds ("(whooshing)", "[INAUDIBLE]"), the answer is "Sorry, I didn't
get that." instead of the chat model. The same words from both go to the chat model as before. A learned
correction and a question that waits for a free answer ("Which room?") come first. Whisper's words face the echo
filter too: the answer's own "Good night, sir." garbled by Parakeet is not the bedtime routine. A sorry inside a chat
keeps the chat going. The log line `heard again` has both texts, whether Whisper's was used, and the time it took.

**Turns.** After an answer the assistant listens a few seconds more without the wake word (6 s on a satellite,
8 s on the Mac), for recognised requests only, so room chatter is ignored. A reply that started in the window counts
even when it ends after it, and the satellite keeps its window open while it is said (at most 15 s more). Not after party mode starts or stops: talk
over the loud music would be taken as a request ("play"). Speech that repeats an answer of the last 30 s is the Sonos heard back and is dropped. An
unrecognised request after a wake gets "Sorry, I didn't catch that." only when Parakeet hears the name in the wake
word itself, so a false wake by the TV stays silent. That check runs as soon as the device wakes, on its own
thread, while the request is still being said and its draft is transcribed. The worker takes the result only when
it needs it: for the music, for the reply, and before a job that acts or speaks. On the worker thread the check
held up the request's draft by about 0.25 s on the cluster. A wake word without the name leaves the music and the TV playing,
and what follows it is taken as in the follow-up window: no small talk, and no long speech unless it opens like a
request, for the whole run, and never the chat model. A question asked back waits a limited time for its reply: "Which room?" (lights or a scene) and the "yes"
before a camera or alarm change for 30 s, the open shopping list for 60 s after the last item, "Remember what?" and
the timers' "Which one?" by their own windows. No lead-in plays while one waits, and a new request drops it.
On the open list, a "no" ("no more", "that's all", "nothing else", "nei", "det var alt") closes it with "Okay,
that's everything.", and the assistant's own "Anything else?" heard back is dropped, not added.
A misheard "I'm leaving" ("Leaving.", "You're leaving.") starts the leaving routine only with the name or in a wake
run whose wake word held the name, never in the follow-up window: the routine turns off the house.

**Follow-ons.** Words no skill takes on their own may go on from the last request answered (`intent/follow_on.rs`):
"what about inside?" after the weather, "and tomorrow?", "how about in Bergen?", "and the humidity?" after a room's
temperature, "and the hallway" after switching the kitchen lights, "a bit more" or "and again" after a volume step,
"and another for 10 minutes" after a timer, "and the tram to Fjellby" after the departures, "and in the bedroom" after
a music request (it does the same there) and "and the bedroom" after a scene. They must open like one ("what about",
"how about", "and", "what's it like", "hva med", "og"); a volume step also takes "a bit more" or "more please" without
one, but not a bare "more" or "again". For the lights, music and scenes the rest must be a room and nothing more ("the
hallway", "in the bedroom", "the hallway lights too"), so "and not the hallway" switches nothing. For a timer it must be
a length, or a name and a length ("and one for the pasta for 10 minutes"); for the departures a mode, a line or a stop
to or from (at most three words), and what it does not name is kept. There is no "and the one after that": each
question asks for the next departures. The rest is joined to the last topic in a sentence the rules parse as usual,
and the result is kept only in the same skill: the forecast and the rooms' readings count as one, and so do switching,
asking about and dimming the lights. After a Norwegian opening the sentence is Norwegian ("hva med inne?" is "hva er
temperaturen inne"), or English when the Norwegian one reads otherwise. A room given to "Which room?" for the lights or
a scene counts as the whole request. A follow-on is taken in the follow-up window, after
a wake, or with the name up to 5 minutes after the last answer, while no question asked back waits; the usual
filters still apply, and "never mind" ends the topic. While a party plays and nothing asked back waits, "<verb> the
party" with a known sound-alike of "stop" ("shop the party", "drop the party") stops it; "join the party" or cheering does not.

**Look-ups.** The exact article comes first; else a search hit counts only when each main word of the topic is
in its title or its first sentences ("Norwegian International Day" found International Men's Day, 25 Nov). With
no article that fits, the chat model answers the request when there is one; without it, "Sorry, I couldn't find
anything about ...". "Turn off the news" and "stop the news" turn off the TV and never start the news reading.

**Ask when unsure.** The look-up takes every "what is ..." that no other rule takes, so a misheard skill word went
to Wikipedia ("What's therapy?" right after a temperature question). The transcriber gives one transcript, so the
only sign of doubt is a topic that sounds like a skill word. `sound_alike.rs` keeps a short table of what the
transcriber writes for the skill words that are easy to mishear (temperature, time, weather, news, timer, alarm,
lights, music, shopping list): "therapy" for temperature, "thyme" for time, "whether" for weather, "noose" for news.
It is an explicit list and not an edit distance, which also matched real topics ("tumor" and "timer"), and the skill
word itself is not in it ("what is music" is a real topic). A "what is" question whose whole topic is in the table
asks "Did you mean the temperature? Or should I look up therapy?" (the first sentence is fixed and rendered ahead)
and waits 30 s for the reply, without the name: "the temperature", "the first one", "first" or "yes" answers the
skill's plain request, "look it up", the topic, "the second one" or "Wikipedia" looks it up, and "no", "never mind"
or "neither" says "Okay." and ends the conversation as "never mind" does. The end of the question heard back from
the speaker ("look up therapy.") is dropped as the assistant's own words. Other words without the name are the room; with the name they are a new request and drop
the question. A typed request and "who is", "tell me about" or "look up" never ask. English only for now; Norwegian
comes later. The log has `asked which` (skill, topic) and `chose` (choice).

**A name said again.** When departures find no stop by the name heard ("I couldn't find a stop called osla esco.")
or a look-up finds no article ("Sorry, I couldn't find anything about Kibberry Toilet."), the name was most likely
misheard. For 30 s, a reply without the name of at most four words that is no request of its own ("Oslo S.",
"Skibby toilet.") takes the name's place in the request, which is then answered again. Longer words are still the
room, a request is its own, and an answer ("Not at all.", "No.", "Okay.") is not a name. The look-up said again gets its lead-in, as the first one did. The log has `name said again` (heard, meant).

**Sir or ma'am.** With `honorific-female` set, the end of the audio before each wake word (1.5 s) goes to a
speaker embedding model (3D-Speaker's CAM++, through sherpa-onnx) and a logistic regression on it that says how
female the voice sounds. It runs on a thread of its own as the device wakes, about 20 ms on an M4 Pro, and is
done long before the answer is worded, so it adds no time. Below 0.85 either way the answer has no honorific.
The chat model's prompt always says `honorific` ("sir"), and the engine turns each sentence of its answer to the
voice's honorific before it is spoken: a prompt that changed with the voice made the server read all of it again
(2.6-3.6 s, 27 Nov).
Follow-ups keep the wake word's verdict; the device's own wake word, which sends no audio, gets none. The
classifier is trained on LibriSpeech by `examples/voice_gender_train.rs`, and `examples/voice_gender.rs` scores
recordings.

**Learning from repeats.** A request that is not understood and said again within 20 s in words that are
("Code rent." then "Code red.", at least half the words shared) pairs the two. Once the same pair has come up
twice, those words mean that request, without a code change; only words that are not understood are ever
rewritten. The pairs are kept in `learned.json` beside the unhandled log, and the web page's Log tab lists them
with a button to forget one.

**Rules first.** `intent/` handles every skill in the catalogue in English and Norwegian. A request the rules do
not understand goes to a language model when `llm-url` is set (any OpenAI-compatible API, with the skills as
tools), else gets the short fallback. The cluster runs without one.

**Open talk.** With `chat-url` set (and no `llm-url`), what no rule takes ("How are you feeling?", "Give me a
cookie recipe.") goes to a local chat model through Ollama's chat API (`talk.rs`): a short butler prompt without
tools, with the household's people from Home Assistant and the notes it was asked to remember, and the last
exchanges of the conversation. The answer streams in and is spoken a sentence at a time, live rather than from
the speech cache, after a cached lead-in that fits what was said: "Good question." for a question, "Of course." for
something asked for, "I see." for something said. The model gets the lead-in as the start of its answer and goes
on from it, so it does not open again ("Good question. That is a great question!"). The model is read on a thread of its own: when it is still quiet
0.4 s after the lead-in has played, a filler follows ("Let me see."), and the first part of the answer may end at a
comma after five words when two more follow it (so ", sir." stays with its sentence), and the first words go out
before the whole first sentence is written. The model starts on the draft (after 240 ms of silence), not after the
utterance's whole closing silence (640 ms): its sentences wait until the utterance ends with the same words, so
nothing is said earlier. More words stop that run (the stream is closed, and Ollama stops at once) and the whole
request is asked again. The log has `chat model started on the draft`, `chat model's draft run stopped` and, on
`chat model answered`, `started_on_draft` (how far ahead it began). The request sets the thread count
(`chat-threads`, the server's CPU limit) and turns thinking off: on the cluster's CPUs both decide whether the first
sentence comes in under two seconds (`docs/benchmarks.md`). Once the model has answered in a conversation, small talk goes to it too, so "I'm sad" fits the talk ("Goodbye"
keeps its own answer). After a chat or small talk answer, after any answer to a request said with the name, and
after the name said alone ("Jarvis."), the follow-up window takes a reply without the name that no rule takes ("I feel sick." after the morning briefing; said alone, "I feel safe." is read as "I feel sick.", a known
mishearing, log `chat request put right`), so a
conversation can go on. Such a reply has at most 12 words, a sentence said twice counted once; the 8-word room-talk filter does not apply to it, and the
echo filter does. Only one such reply in a row goes on: after it, the name is needed again, as the TV in each
follow-up window kept a chat going for 3 to 6 answers (27 Nov). Words that open like a command for the house
("turn", "switch", "play", "pause", "volume", ...) and that no rule takes never go to the chat model, which would
pretend to do them; the answer is "Sorry, I didn't get that." The same goes for a sentence of at most 5 words that
names a thing of the house (lights, lamp, music, TV, volume, ...) and does not open like talk ("Of all the lights."
was "turn off all the lights" with its opening cut, 29 Nov). A scrap after the wake word, at most one word besides
fillers and sounds ("Wow.", "So", "And then"), is a turn that a pause cut short: it gets no reply (log `a fragment;
no reply`), and the rest of the request comes as the next utterance. A short reply in a chat is not a scrap. After a wake without the name (mostly the TV), the weather is
answered only when a weather sentence does not open like a remark: "What do you like about pork? It's cold!" got the
weather (6 Dec), "Weather?" still does. Spoken words
outside a chat go to the chat model only when they are shaped like something said to it (`said_to_someone`): they
end in a question mark, open like a question ("what", "how", "do", "can dogs ..."), ask for something ("tell",
"give", "a poem", "a recipe", "more about ..."), or talk about oneself or to it ("I", "my", "you", "let's"). Typed
and phone requests skip this test, and so do words said in a chat, with or without the name. On 6-13 Dec every spoken chat answer went to words that were none of these, misheard
("Proposal cat.") or the room ("It worked, let's go."), and the model gave each a meaning. Said with the name, such
words get "Sorry, I didn't get that."; after an answer, without the name, no reply. Inside a chat any short reply
still goes on ("Tired. Long day."). An acknowledgement ("Okay.", "Mm-hmm.", "I suppose.", "Nice one.") is no reply,
except to a question the model asked. The prompt tells the model the words come through a microphone and may be
misheard and asks it for the same sorry to words that make no sense (it seldom says it; the test above does that
work, and a sorry from the model opens no chat), and to guess no mood: with "show that you care
first" and two examples about feelings it gave tea, poetry and books to words without a clear topic. In such a conversation an echo is a run of words from the end of the answer ("Sir.", "Reality of this
home."), not any of the words said lately, as a chat answer has so many that "Tell me." counted as one. The prompt gives the model a personality
with examples of its manner: with rules alone, Gemma refused recipes and said it had no preferences. A
phone or Assist gets the answer as words. When the model is down, the rules' fallback answers. Once a minute in
quiet time, and after a request failed, the engine asks Ollama (`/api/ps`) whether it still holds the model; a new
or restarted Ollama has none, and a cold load from the cluster's NFS takes up to minutes. The engine then loads it in
the background with a 5 minute limit (log: `chat model not in memory; loading it`, then `chat model loaded`), and
until it is loaded a request gets the fallback at once (`chat model still loading; the fallback answers`): a request
that waited for the load gave up after `chat-timeout-secs`, and that made Ollama give up the load too. The model cannot act:
the house stays with the rules. Gemma 4's sliding-window attention lets Ollama roll its prompt cache back only to the end of a prompt it read
recently: a new question after the same system prompt was read whole again (2 s), as no earlier prompt ended there. So every request starts with a
fixed base, the system prompt and four example exchanges, and the base is read ahead at start, after each answer when
the prompt changed (the satellite's room, a note) or the history was cut (with the history kept), and in quiet
time once a conversation is over (0.2 s while the server still keeps it). A first question then reads only its own
words (0.2 s). The prompt is kept the same text between answers: the household's people
are read from Home Assistant every 30 minutes, not per answer, and a changed prompt (a new day, a new note) is sent
to the model in the background while the house is quiet. The history grows to twelve exchanges and is then cut to
four at once, and it holds the model's own words, so its start also stays in the cache. A new conversation starts
with no history (an earlier one, over, does not come back), and a rule's answer is kept as its first sentences, at
most 30 words (the morning briefing, a Wikipedia text). The log has `chat model answered` (first sentence, total
time, `read_tokens`, the whole prompt, and `read`, the time to read what the cache did not hold: 0.15-0.35 s for one
new exchange, about 150 tokens a second for the rest; and `tokens_per_second`).

**Skills.** One module each under `voice-assistant/src/` (weather, transit, power, music, timers, shopping,
lights, scenes, house, lockdown, tv, news, lookup, calc, distance, party, smalltalk, jokes). A skill's module holds
its Home Assistant calls and its answers; the engine's worker keeps only what needs the conversation or the
engine's state: which lights "them" and "undo" mean, questions asked back, the music held for a request, party
mode, the screen and the speech. A Home Assistant skill returns a `skill::Done` (the answer, the lights it
changed, a question it asked, a screen to show), and the worker applies it (`assistant/home.rs`). `catalogue.rs`
lists the skills for people: what each does, its data source, the calls it makes and example phrases, which the
tests parse.

**Weather.** MET's forecast reaches about nine days (hourly for the first two and a half, then in six-hour
steps), so a question about tonight, tomorrow, a weekday ("on Saturday", "på lørdag") or the weekend is answered
from it, and a day past its end is said to be ("The forecast doesn't reach Wednesday yet."). Times in a question
("in the morning", "at 6", "later") are never taken for the place; "at home" and "here" are the home. "Will it
rain later", "do I need an umbrella" and "should I bring a jacket" are answered from the hourly steps: when rain
starts or stops for the rest of the day (at least six hours ahead) or tonight. "How windy is it" says the wind in
m/s, calm or not. A place is looked up in this order: the home by its name, a larger Norwegian town (also spelled
without Norwegian letters, "Tromso") or a known mishearing of one ("us of" and "all slow" for Oslo), an exact match
in Norway from Open-Meteo's geocoder, the home or a town the whole name sounds close to (`names.rs`, a key of five
letters or more and one letter off: "Bergan", "Mold"), an exact match anywhere (so "Malta" is not Alta), a weaker
sound-alike, then the geocoder's best match anywhere. A sound-alike also answers when the geocoder is down.
"Lerwick" is one letter off Larvik and ends up there. Places found or not are kept in memory. "Next Monday" asked
on a Monday is a week ahead, and "tonight" asked after 04:00 is the coming evening.

**Departures and power.** Departures come from the stops within a walk of home, by mode and by line. A number
is a line only with a clear cue ("line 31", "bus 31", "the 31 bus", "37-buss", "neste 37", "next N12"); "the next
2 buses", "the next 10 mins" and "the 8:15 train" are a count and times. A destination is a trip from home, which
also says when to leave; with a line, only trips riding it count, and none is said as such rather than the line
going the other way. "From Nationaltheatret" looks the stop up in Entur's geocoder, preferring one that serves
the mode asked ("next train from Lysaker" is the station), and answers from it; "from the stop" is the stop near
home. Electricity prices answer the price now, the cheapest or dearest hour, the cheapest hour within the next
hours ("cheapest in the next 3 hours"), and the cheapest whole hours in a row ("the cheapest 3 hours", "when should
I run the dishwasher": 3 hours, 2 for the washing machine or dryer, 4 to charge the car), averaged by time over
hourly or quarter-hour prices. A stretch starts now, counting only what is left of the price under way, or at a
later price. Without "today", "tonight" or "tomorrow" it runs over every price known, past midnight once
tomorrow's prices are out (around 13:00); before that the answer says they aren't out yet. Reminders and timers
("remind me to run the dishwasher in 3 hours") are never price questions.

**Home Assistant.** REST only (`ha.rs`): one template call lists every light with its area, service calls do the
rest. Writes that the answer does not depend on (lights, scenes, the lockdown, routines, ringing a phone, pausing
and resuming music) go to a queue on a thread of their own and run in order, because Home Assistant answers a
Hue call only once the lights have switched (0.5-0.7 s). A failed queued call is said afterwards. Starting music
answers at once, since Music Assistant answers a play call only once the speaker plays; a call that fails is
said afterwards ("Sorry, I couldn't play that.").
A room said in a music request ("play jazz in the kitchen", "pause the music in the bedroom", "spill musikk på
badet") picks that room's Music Assistant player: the one in that Home Assistant area, else one named after the
room. Only the room words both languages share (`ha::ROOMS`) count, and only at the end of the request or
before "and", "please" and the like, so "Dancing in the Dark" and "play In the Kitchen" stay titles; without a
room it is the `speaker`. Two rooms ("in the kitchen and the bedroom") play in the first, and the answer says one
room at a time. A room with no player is answered with the rooms that have one, except after a song search:
"Dancing in the Kitchen" with no kitchen speaker is searched as the whole title. A room the language model names
is looked up the same way and never played here instead. Rooms and queue words are taken off first and the rest
is parsed once: parsing again for each took exponential time on long input, and `parse` reads at most 60 words.
"Pause the music" is still acted on from the draft; if the request goes on to name another room ("... in the
kitchen"), what the draft did here is undone (resumed, unmuted or the volume put back) and the command goes to
that room. A draft ending in "and" waits. "Play Hello after this song" (or "next in the queue", "queue Hello
next") and "add Rumours to the queue" use Music Assistant's `enqueue` (`next`, `add`) and leave shuffle alone; a
bare "next" or "after this" ends a title ("Thank U, Next"), and "queue this song" queues the one playing. What
`enqueue` does with nothing playing is unverified. "What's next?" reads `music_assistant.get_queue`; "move the
music (in the kitchen) to the bedroom" calls `music_assistant.transfer_queue` from the room said, else the player
that has music (the speaker's first). A command for the room the request was made in (its player is the speaker
or one paused for the request) counts as one for here: stopping, pausing or muting the music keeps it from
playing on after the answer, and new music replaces it. Moving music from another room leaves this room's alone.
A light level change keeps a snapshot scene (`scene.lights_undo`) of each lamp first (a room group is expanded
to its members), so "undo" puts every lamp's brightness and colour back and leaves the ones that were off off. A
scene, party mode or a lockdown since then leaves nothing to undo, though "them" still means those lights. Party mode keeps `scene.party_restore` from
before it and puts it back a second after the stream stops; a lockdown in that second takes the snapshot over
for standing down. A party started during a lockdown keeps no snapshot of the red lights: ending it turns them
red again, and standing down ends it first. "Stand down" with no lockdown leaves a party alone, except one "what do you think
about open source?" started: that one ends with its song and its TV.
The house status ("is everything okay at home?") is one template call (`house::snapshot`). Its batteries follow
the battery skill's rules, because both put the same template part (`sensors::battery_states!`) in their call and
use the same sentences: under 20 percent or a binary "battery low" sensor that is on, phones left out by the
`mobile_app` integration, one battery per device (the lowest level), and sensors that went unavailable named as
not reporting.

**Speech.** English through Kokoro, voice `am_onyx`: from a Kokoro-FastAPI server (`english-tts: kokoro`, a
Python sidecar in the cluster) or inside the engine through sherpa-onnx (`english-tts: kokoro-onnx`, the f32
v1.0 model, 16-31% faster on the same CPUs and no server), or Phonon 31M inside the engine (`english-tts: phonon`,
`phonon-voice: Hugh`, Gradium's Rust runtime `ptts`, int8 weights unless `phonon-f32`): streamed as it is made, so the
first sound comes in about 50 ms on the cluster's CPU instead of after the whole sentence, and it says numbers
itself. `phonon-temperature` 0 (the default) gives the same take every time. Its model and voice are pinned to one
Hugging Face commit each. Norwegian through Piper over Wyoming or macOS `say`. `speech-cache` keeps every fixed sentence on disk, one folder per voice:
about 8,000 (openers, remarks, lead-ins, jokes and small talk in each way the persona puts them, confirmations,
every volume level, the time left on a single timer, every minute of the day, the home's lights and room
temperatures from Home Assistant). They are rendered ahead on a thread of its own with a second copy of the
voice, so an answer never waits for a sentence being rendered, and no new one is started while a conversation
lasts. What is said most goes first, back to back; the long tail follows at half speed. Only sentences missing
from the folder are rendered, so after a deploy only new wording costs time. After each refresh of the
forecast and the prices, today's own answers to them are rendered first. The cache also counts what is spoken
(`spoken.json` beside the voices' folders): a sentence heard three times is kept even with live numbers in it, and
the 500 heard most are rendered first after a start, so a new voice has them ready soonest. Sentences with numbers are
kept only for a few frequent shapes. Fixed wording and live data are separate sentences, so only the data is
synthesized. A slow skill opens with a cached lead-in ("Checking the forecast, sir.") while it fetches. The home's forecast
and the electricity prices are fetched every 4 minutes while idle, so those answers need no request and skip the
lead-in, which would only hold them back by its own 2 s. When MET cannot be reached, a forecast up to six hours old
still answers. A sentence heard before it was rendered is logged as `speech not rendered ahead`.

**Satellite bridge.** `voice-esphome` speaks the ESPHome native API (plaintext or Noise) the way Home Assistant
does, so the engine takes the device's microphone in place of Assist. Answers are wavs on the engine's HTTP port
(`/speech/<id>.wav`), streamed while they are synthesized; with `answer-player` Home Assistant announces them on
another media player. Timers count down on the Voice PE's LED ring through the ESPHome timer events; one that runs out is
cancelled there, so the device does not ring for 15 minutes, and the engine announces it once. Timers,
reminders and safety warnings play where answers play (`answer-player`, else the device): the Voice PE stopped its
own announcement of a finished timer after 0 bytes. What Home Assistant sends to `POST /api/announce` plays there
too, or on the room's speaker (a media player in that area that can announce, its own before Music Assistant's), as
an announcement over its music.

**Timers, reminders and alarms.** `timer.rs` parses durations and times of day ("at 5", "at 17:30", "half past
six", "tomorrow at 8", "klokka 7", "fem over halv åtte"); a number that counts things ("look at 2 houses") is not a
time. An hour without am or pm is the next of the two within 12 hours, and for a
wake-up alarm the morning. "Tomorrow" said before 05:00 is the coming morning. "In 10 minutes" wins over an hour
later in the sentence ("remind me in 10 minutes to call Anna at 3"). A wake-up alarm is a timer that rings, "snooze"
sets it again for 9 minutes, and "move my alarm to 7:30", "push my alarm back 10 minutes" or "10 minutes earlier"
replaces the one that is set ("an extra alarm" is a new one); while it rings, later is a snooze that long. With
several, "Which one?" takes only an answer for 30 s: "the first one", "the 7 pm one", "the pasta one",
"pastatimeren" or "both"; a reply with a verb ("pause the pasta one") runs as a request of its own. They are
kept in `timers-file` (default `timers.json` next to `unhandled-log`) with wall-clock end times, so a restart (every
deploy) keeps them. Those that ended while the engine was down are dealt with when a satellite connects, or a minute
after the start: a reminder is still told ("It was due at 14:30."), a timer up to 10 minutes late is told that it
ended, an alarm up to 30 minutes late rings; anything later is dropped.

**Notes.** `memory.rs` keeps what it is told, and its rules are narrow because they run before most skills: a
note is a statement after "remember that", "make a note that" or "husk at", or "remember my/the X is ..."
("remember the milk", "remember to ...", "husk å ..." are not notes). It is said back in the second person
("Your bike is in the shed.") and is about the words before its verb ("Ingrid's bike", "the spare key"), the thing
after "put"/"la" ("I put my bike in the shed"), or parking ("I parked on level 3"). A new note replaces an old
one only when both are about the same thing and say the same kind of thing (where, when, or something else), so
"the dentist is on Friday" and "the dentist is Dr Hansen" are both kept. Recall is "what did I say about ...",
"what do you remember (about ...)", "where did I put/park ...", "hva sa jeg om ...", "hvor la jeg ..."; "where is
X" is answered from a note about X only when no person (by the whole name), zone, phone or known town is meant
("where's my phone" and "where did I put my phone" still ring it; "where is Ingrid's bike" is about the bike), and
a note of where it is comes first. A recall or a forget that finds no note goes to the other skills as before ("what
did I tell you about the timer", "forget the milk"). A note is said back in its own language. "Forget X" (forget/glem only, never with a timer, alarm, reminder or list word, and not "forget
it") matches what notes are about, and asks first when several match; "forget everything" always asks. At most
50 notes, kept in `memory-file` (default `memory.json` next to `unhandled-log`), written aside, synced and
renamed; an entry that does not read loses only itself, a damaged file is set aside under a numbered name, and a
file that cannot be read is left alone and not saved over. Passwords, PINs, codes, Wi-Fi keys, card numbers and
lock, safe, alarm or key box numbers (digits said apart too; not times or years) are refused, since anyone in the room can ask for a note. Notes are never in the speech cache, in
whatever words the persona says them; "Remember what?" takes the next request only if it gets past the usual
follow-up filters, and the web page's preview leaves such questions alone.

**Screens.** `web: true` serves on the metrics port. `/` is the dashboard: Home (an overview: the face, the
clock and forecast, every room's lights and climate, buttons for the whole apartment (all on, all off, one colour
everywhere, party mode, the lockdown), each room's temperature, quick switches, the house's status, what plays, the
shopping list, the latest requests and today's numbers), Lights, Automations (a page for each routine and light request, and one to
type any request: what it would change on each lamp now, worked out by the code that runs it through
`/api/plan`, without switching anything), Climate (trends over 24 hours, the forecast,
sensors, batteries), Media, House (people, the alarm, the camera, automations, the network, updates, every device's
settings), Map (every skill, and how a phrase is understood), Log (what no skill handled) and System (version,
models, connections, the speech cache, response times). `/tv` is the screen "show the weather on the TV" opens.
Rooms and devices come from Home Assistant (`control.rs`, one template call that all screens share); nothing is
listed in the code. The page has no login and the TV opens it too, so the engine allows it lights, scenes,
switches, players, selects, numbers, the shopping list and arming the alarm, and refuses disarming, buttons
(restarts), updates and the network's switches other than the guest Wi-Fi. `/api/activity` has the requests since
the start (in memory, about a day's worth). `POST /api/ask` (with `ask-token`) is the one way in that runs any request, as
if said in the room, and answers in text: for a phone, behind a bearer token (`deployment.md`). With `wyoming-bind`, `wyoming_server.rs`
offers the listener and the voice to Home Assistant over Wyoming, so its Assist hears and speaks like the satellite
(`home-assistant.md`).

**Real-time audio path.** The UDP transport, jitter buffer and model thread (`voice-proto`, `voice-rt`,
`voice-engine`) do no heap allocation after start; `tests/loopback.rs` checks that under an allocator that aborts.
The original codec loop (`--processor mimi`, Kyutai's Mimi) and `--processor passthrough` still run on the same
path, for measuring transport latency.

## Wire protocol

UDP, one datagram per 20 ms packet of 24 kHz mono s16 PCM (480 samples, 384 kbit/s), 12-byte header.

1. The client sends `Hello` with a session id and resends it until the server answers with `Hello`.
2. Audio `seq` starts at 0 after `Hello`. The server reorders within `--jitter-depth` packets (default 2) and
   conceals what is lost.
3. `Bye` closes the input. The server pads the last frame and still sends the tail of the output.

One session at a time; a satellite bridge opens an ordinary session, so `make assistant` cannot connect while a
satellite is attached. A client that disappears without `Bye` holds the session for `--session-timeout-secs`
(default 5). `Codec::Opus` is reserved in the header but not implemented.

## Metrics

`/metrics` is Prometheus text, `/healthz` answers 200. Histograms: `voice_jitter_wait_seconds`,
`voice_mimi_encode_seconds`, `voice_engine_step_seconds`, `voice_mimi_decode_seconds`,
`voice_frame_process_seconds`, `voice_frame_total_seconds`; the gauge `voice_realtime_factor` must stay above 1.
Counters worth alerting on: `voice_ring_overruns_total`, `voice_process_errors_total`, `voice_packets_lost_total`.
The assistant's own timings are log lines: `heard` (transcription), `answering ... after` (deciding),
`spoken ... after_speech` (end of speech to the first answer audio), `answer heard on the device` (the Sonos
starting, from the announce) and `answer stream` (each fetch of an answer, see `docs/voice-pe.md`).
