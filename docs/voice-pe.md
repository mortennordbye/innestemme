# Voice satellites (Home Assistant Voice PE)

The engine can be the voice assistant of an ESPHome voice device (Home Assistant Voice PE, other ESPHome voice
builds, Linux Voice Assistant) instead of Home Assistant's Assist pipeline. It makes the same native API
connection Home Assistant makes (plaintext or Noise-encrypted, crate `voice-esphome`), takes the microphone, and
answers with its own listener, skills and voice.

## Setting one up

1. Add the device to Home Assistant as usual (ESPHome integration), then disable its **Assist satellite**
   entity. A device streams to one voice assistant only; with that entity disabled, Home Assistant keeps the
   device's other controls (LED ring, volume, mute) and leaves the voice to the engine.
2. Flash the firmware in [`firmware/`](../firmware/README.md) (`DEVICE=<ip> make firmware-flash`) and leave its
   **Wake word in innestemme** switch on: the device then streams its microphone all the time and the engine
   detects the wake word. The official firmware has no such mode; with it, the device's own wake word starts a
   run and the next utterance is the request.
3. Settings: `satellite: <device ip>:6053`, and the device's API encryption key (base64, a secret) in
   `VOICE_SATELLITE_KEY` or `VOICE_SATELLITE_KEY_FILE`. The key is the `noise_psk` Home Assistant set when the
   device was added (the ESPHome entry in `.storage/core.config_entries`).
4. Wake word in the engine: `wake-model: hey_jarvis` (an openWakeWord model, downloaded on first start to
   `$HF_HOME/openwakeword`; the pretrained models are CC BY-NC-SA 4.0) or the path to a `.onnx` model of your
   own, and `wake-threshold` (0.65 in the cluster). Scores from 0.2 up to the threshold are logged as
   `wake word missed`. With `wake-check-from` (0.15 in the cluster), a miss that peaks at or above it goes to
   Parakeet, and the device wakes when the name is in it (`wake word confirmed by its name`, else `no name in
   the wake word`). There, a few everyday words Parakeet writes for the name also count right after "hey"
   ("Hey German", `AFTER_GREETING` in `dialog.rs`). The model scores some voices well under the threshold, and the TV hardly ever says the
   name. The check adds about 0.3 s to those wakes; the audio said meanwhile is kept for the request.
5. Answers: the device fetches them from the engine's HTTP port (`/speech/<id>.wav`); set `public-url` when the
   address it reaches the engine on is not the engine's own (a Kubernetes LoadBalancer). `answer-player:
   media_player.living_room` announces them on a Home Assistant media player (a Sonos) instead, at
   `answer-volume`; the device only listens then.

The engine serves one satellite at a time and reconnects with backoff when the connection drops. Only one engine
can hold a device: stop a laptop instance before the cluster's starts, or the two take turns.

## What it does with the device

- **Streaming answers.** The answer's URL goes out with the run's start, the device is told to play it
  (`tts_start_streaming`) with the first audio, and the wav is served chunked as it grows.
  `satellite-stream: false` serves each answer once it is complete.
- **Questions keep the conversation open.** An answer that ends in "?" ("Which room?", "For how long?") makes the
  device listen again without the wake word (`continue_conversation`); not with an answer player, which the
  device would hear.
- **Follow-ups.** With `wake-model` and an answer player, the engine listens for 6 s after an answer has played
  ("And turn off the kitchen."), recognised requests only, and with `chat-url` a short reply for the chat model.
  Speech that started in the window keeps it open until it ends, at most 15 s more.
- **The answer on the player is announced when the request is heard**, before it is worded, so Home
  Assistant's call and the Sonos fetch overlap the wording; the stream sends the audio once it exists. The
  device's run still ends when the answer is worded. A request the worker says may end without words ("pause the
  music", "never mind", one no rule takes) is announced only when words come, since an announce ducks the music.
  One announced early that ends without words, or gets none within 3 s, plays 0.3 s of silence
  (`no words for the answer announced early: ending it`). The follow-up window counts from the later of the
  announce plus 0.8 s and the first audio plus 0.4 s.
- **Interrupting.** "Hey Jarvis" over an answer stops it and listens. Under the loud player the wake word often
  scores low, so a near miss over the answer also goes to the name check, at most once every 3 s, and not while
  the answer itself says the name. The name alone stops the answer and listens; a stop said next ("Stop.", "Be
  quiet.") ends the conversation, even with music playing. A stop next to the name in the checked audio ("Stop,
  Jarvis") ends it at once (`stop over the answer by="name"`); "Jarvis, stop the music" is a request. The
  center button over an answer ends it too (`by="button"`). After a stop nothing is said, no follow-up window
  opens, and the chat starts afresh.
- **The room.** "Turn off the lights" without a room means the satellite's room: its area in Home Assistant,
  looked up by the device's name when it connects. `room` overrides it. Renaming the device in Home Assistant
  breaks the lookup.
- **The LED ring is not a lamp.** Home Assistant lists the ring (and network gear's status LEDs) as lights;
  "all the lights", "everything off" and a room leave anything with "LED" in its name alone. Naming it
  ("turn off the LED ring") still works.
- **Timers.** The Voice PE's LED ring gets the ESPHome timer events and counts down. A timer that runs out is
  cancelled on the device, which would otherwise ring for up to 15 minutes and stop only on its button or its
  own "stop" word. The engine announces it once instead, with a chime, where answers play (`answer-player`,
  else the device): the device's own announcement of it stopped after 0 bytes on 19 Dec 2026. Reminders and a
  wake-up alarm ("wake me up at 7") are announced the same way; "snooze" after the alarm sets it again for 9
  minutes. When the engine connects it sends the device the timers that are running, so the ring shows them
  again after a restart.
- **The device's own wake words.** `satellite-wake-words: [Hey Jarvis]` turns on those of the device's wake
  words each time the engine connects; Home Assistant's selects for them go through the disabled satellite
  entity and no longer reach it.
- **Recordings.** `dump-utterances: <dir>` keeps every utterance and run as a wav; a run's wav starts two seconds
  before the wake word. What the microphone hears while an answer plays on the player is kept as
  `answer-<ms>.wav` (2 minutes at most), to measure the echo under the answer, and a near miss of the wake word
  the name check heard no name in as `wake-<ms>.wav` (2 s, about 80 a day, mostly the TV). `examples/wake_score.rs` and `examples/wake_text.rs` score them. `dump-keep-days: <n>`
  deletes recordings made more than n days before the newest one, checked every hour (default: keep all); a
  week with nobody talking to it deletes nothing (near misses from the TV do not count as use).

## When it seems to stop responding

- **Check both sides before guessing.** The engine log shows what was heard and answered
  (`kubectl -n innestemme logs deploy/innestemme`); a working start logs `satellite connected` and
  `satellite room from home assistant`. The device's own log (any ESPHome API client calling `subscribe_logs`
  with its key) shows its detections and state changes.
- **A loud answer player next to the device deafens its own wake word detector** for several seconds; the
  device's echo cancellation only removes its own speaker. With the wake word detected in the engine this
  matters less; keep `answer-volume` moderate (0.50 in the cluster).
- **The device's own Hey Jarvis model is marginal:** a real voice scored 0.84 to 0.86 against its most sensitive
  cutoff of 0.83, where openWakeWord scored the same voice at 0.99 and ordinary speech at 0.24 at most. That is
  why `wake-model` exists.
- **How long the Sonos takes.** Each fetch of an answer logs one `answer stream` line when the response ends,
  in milliseconds from the announce: `announce_ms` (Home Assistant's call returned), `fetch_ms` (the Sonos
  asked for the URL), `audio_ms` (the first audio existed), `sent_ms` (the first audio went out), `ended_ms`
  (the response ended), with `bytes` sent and `complete` (false: the Sonos hung up). -1 means it did not
  happen. Then `fetch_ms` is the call and the Sonos start, `sent_ms - fetch_ms` the wait for the words, and
  `answer heard on the device ... after` the sound in the room, all from the same announce. In Loki:
  `{namespace="innestemme",container="innestemme"} |= "answer stream" | logfmt`. Answers on the device itself
  log the line too, counted from when their URL was made, with `announce_ms=-1`.
- **An answer whose end is lost does not block the device.** When the engine gets no word from the
  assistant for 60 s during an answer (after the last audio has played, on a streaming device), it ends the run
  and logs `the answer's end did not come: ending it`. Before that, the device's runs are refused.
- **Saying the wake word again during a run stops the run** on the official firmware (the engine logs
  `device ended the run`); the patched firmware ignores a second detection within 3 s.
- **A stuck device** can be restarted with its Restart button (shown by the patched firmware) or over the API.
- **Testing without talking:** `cargo run -p voice-esphome --example fake_satellite -- 127.0.0.1:16053
  question-16k.wav answer.wav` pretends to be a device (`--speaker` for streamed answers, `--timers` for a timer
  display, `--stay 15` to stay connected, `--then reply.wav` for a reply when the conversation stays open,
  several wavs comma separated for one question after another). Playing a synthetic "Hey Jarvis" on the real
  speaker works too, but is heard in the room.
