# Benchmarks

Every measurement so far, oldest first, each dated: what the choices in the engine rest on. What runs today is
Parakeet for listening, Kokoro for speech and openWakeWord for the wake word; the Pocket TTS and Kyutai STT
sections are kept as the reasons they were dropped. The latest: [answer latency](#answer-latency-against-a-fake-home-assistant-2026-10-18).

## The audio path (M0)

Per-frame step time of the speech stack. One frame is 80 ms of audio, so a stage keeps up with real time when its
`whole frame` mean stays under 80 ms (RTF above 1). RTF is 80 ms divided by the mean.

Decision D1 depends on the hyper1 rows, which are still missing. The Mac rows are only a sanity reference: Apple
Silicon has several times the memory bandwidth of the x86 hosts and runs candle's NEON kernels, not AVX2.

### Results

| host | cpu | threads | simd | stage | frames | mean ms | p50 ms | p99 ms | max ms | RTF |
|---|---|---|---|---|---|---|---|---|---|---|
| mac-dev | Apple M4 Pro | 4 | neon | mimi encode | 250 | 14.17 | 14.07 | 15.95 | 19.85 | 5.65 |
| mac-dev | Apple M4 Pro | 4 | neon | mimi decode | 250 | 13.88 | 13.56 | 23.61 | 23.79 | 5.76 |
| mac-dev | Apple M4 Pro | 4 | neon | whole frame | 250 | 28.05 | 27.65 | 37.90 | 38.11 | 2.85 |
| mac-dev | Apple M4 Pro | 1 | neon | mimi encode | 250 | 27.22 | 25.63 | 55.35 | 56.16 | 2.94 |
| mac-dev | Apple M4 Pro | 1 | neon | mimi decode | 250 | 26.24 | 24.68 | 45.16 | 46.93 | 3.05 |
| mac-dev | Apple M4 Pro | 1 | neon | whole frame | 250 | 53.46 | 50.60 | 81.31 | 92.62 | 1.50 |

Measured 2026-09-21, release build, synthetic input, machine otherwise in normal desktop use.

Still to measure:

- hyper1 (i5-11400T), Mimi only, 3 and 4 threads. The M1 target is p99 under 40 ms for encode + decode on 3 cores.
- hyper1, Moshi 7B q8. Expected 220 to 330 ms per step, which would confirm that it is ruled out.
- hyper1, LFM2.5-Audio-1.5B through its x64 runner. `voice-bench` does not cover this; it needs the vendor runner.

### Running it

```
cargo build --release -p voice-bench
./target/release/voice-bench --label hyper1 --threads 3 --header            # Mimi only
./target/release/voice-bench --label hyper1 --threads 3 --bench moshi       # adds the Moshi 7B q8 step
```

Rows go to stdout, progress to stderr, so `>> rows.md` collects a clean table. `--wav-in` replaces the synthetic
signal with a 24 kHz mono 16-bit file. Weights come from the Hugging Face cache or are downloaded on first use:
about 385 MB for Mimi, about 8 GB for Moshi q8, which also needs roughly 10 GB of RAM. `--mimi-model` and
`--moshi-model` take local paths instead.

#### On hyper1

A one-off Job, pinned to hyper1 and sized like the planned pod. It is a manual debugging run, not part of the
GitOps tree: create it, read the rows from the log, delete it. Replace the tag with a real CI build.

```yaml
apiVersion: batch/v1
kind: Job
metadata:
  name: voice-bench
  namespace: innestemme
spec:
  backoffLimit: 0
  ttlSecondsAfterFinished: 86400
  template:
    spec:
      restartPolicy: Never
      affinity:
        nodeAffinity:
          requiredDuringSchedulingIgnoredDuringExecution:
            nodeSelectorTerms:
              - matchExpressions:
                  - key: topology.kubernetes.io/zone
                    operator: In
                    values: [hyper1]
      containers:
        - name: voice-bench
          image: ghcr.io/mortennordbye/innestemme:sha-0000000
          command: ["/usr/local/bin/voice-bench"]
          args: ["--label", "hyper1", "--header"]
          env:
            - name: VOICE_THREADS
              value: "3"
          resources:
            requests: { cpu: "3", memory: 2Gi }
            limits: { cpu: "3", memory: 2Gi }
          volumeMounts:
            - name: models
              mountPath: /models
      volumes:
        - name: models
          emptyDir: {}
```

For `--bench moshi` raise memory to 12Gi and give the `emptyDir` room for 9 GB. The namespace's
CiliumNetworkPolicy selects `app: innestemme` only, so this pod's download is not restricted by it.

On x86 the `simd` column must show `avx`. If it shows `scalar`, the binary was built without
`-C target-cpu=x86-64-v3` and the numbers are meaningless.

The `--bench moshi` path compiles but has not been executed yet. The development Mac did not have the disk space
for the weights.

## Kyutai STT-1B (assistant), Mac only

Removed on 2026-10-18 (slower than real time on a CPU; Parakeet replaced it), and `--bench stt` with it.

`voice-bench --bench stt --wav-in <spoken wav>` times one streaming step (its own 32-codebook Mimi encode plus the
1B LM) and prints the transcript on stderr. Local numbers from 2026-09-23. The homelab CPUs are slower than
this Mac, so these rows are an upper bound, not a prediction for hyper1.

| host | cpu | threads | simd | stage | frames | mean ms | p50 ms | p99 ms | max ms | RTF |
|---|---|---|---|---|---|---|---|---|---|---|
| mac | Apple M4 Pro | 4 | neon | stt-1b step (mimi 32 cb encode + lm) | 100 | 88.98 | 87.87 | 111.33 | 113.24 | 0.90 |
| mac | Apple M4 Pro | 8 | neon | stt-1b step (mimi 32 cb encode + lm) | 60 | 89.62 | 89.01 | 104.06 | 104.06 | 0.89 |
| mac | Apple M4 Pro | 10 | neon | stt-1b step (mimi 32 cb encode + lm) | 60 | 92.11 | 91.90 | 96.66 | 96.66 | 0.87 |
| mac | Apple M4 Pro | 4 | metal | stt-1b step (mimi 32 cb encode + lm) | 100 | 20.20 | 19.41 | 43.02 | 64.08 | 3.96 |

More threads do not help on the CPU. The weights load as f32 (bf16 on disk), so every step reads about 4 GB, and
memory bandwidth is the likely limit. Quantized weights are the first thing to try for the cluster.

## Kyutai Pocket TTS (assistant's English voice), Mac only

Removed on 2026-10-18 (Kokoro replaced it on 2026-10-10), and `--bench pocket` with it.

`voice-bench --bench pocket --precision f32|q8 --threads N --frames 5`: a two-sentence reply (8.5 s of audio),
5 runs after a warm-up, voice "alba". "first audio" is from the call to the first 80 ms chunk; RTF columns are
not meaningful for these rows, the speed is the stderr line. Local numbers from 2026-09-23.

| host | cpu | threads | precision | stage | runs | mean ms | p50 ms | p99 ms | max ms | x real time |
|---|---|---|---|---|---|---|---|---|---|---|
| mac | Apple M4 Pro | 1 | f32 | whole utterance / first audio | 5 | 2343 / 109 | | | | 3.6 |
| mac | Apple M4 Pro | 2 | f32 | whole utterance / first audio | 5 | 1413 / 61 | | | | 6.0 |
| mac | Apple M4 Pro | 3 | f32 | whole utterance / first audio | 5 | 1153 / 45 | | | | 7.4 |
| mac | Apple M4 Pro | 1 | q8 | whole utterance / first audio | 5 | 1495 / 53 | | | | 5.8 |
| mac | Apple M4 Pro | 2 | q8 | whole utterance / first audio | 5 | 965 / 31 | | | | 9.0 |
| mac | Apple M4 Pro | 3 | q8 | whole utterance / first audio | 5 | 857 / 24 | | | | 10.2 |

## Language model fallback (2026-09-24, M4 Pro, Ollama 0.33.3 in OrbStack, 8 threads, CPU)

12 requests the rules miss (`cargo run --release -p voice-assistant --example llm_eval`): skill calls
(weather follow-up, lights, music, joke), ignoring talk meant for someone else, general questions in
English and Norwegian.

| Model | Right | Mean | Notes |
|---|---|---|---|
| qwen3:1.7b | 7-8/12 | 0.3-0.4 s | describes actions instead of calling tools, invents facts |
| qwen3:4b (thinking) | 0/12 | 3.6 s | thinks aloud, ignores `reasoning_effort` |
| qwen3:4b-instruct | 12/12 | 0.48 s | chosen |

- llama.cpp with its default thread count (the VM's 14 cores) ran at 0.5 tokens/s; 8 threads gave
  ~140 tokens/s. Set `num_thread` to the CPU limit in containers.
- The system prompt and tools must not change between requests (no clock, no language line), or
  the prompt cache misses: a follow-up took 4.2 s before and 0.87 s after.

## Language model fallback, newer small models (2026-10-31, M4 Pro, Ollama 0.40.13 in colima, 6 CPUs, 4096 context)

`llm_eval` now scores itself: 42 phrased requests the rules miss, and 20 transcripts the rules did not
understand on the Voice PE from 24 to 31 October (mishearings, the room, the TV, an answer heard back).

| Model | Download | Phrased | Heard | p50 | Notes |
|---|---|---|---|---|---|
| qwen3:4b-instruct | 2.5 GB | 38/42 | 17/20 | 0.84 s | best; misses are mostly harmless (who's home for "everything fine back home") |
| qwen3.5:4b | 3.3 GB | 36/42 | 15/20 | 4.5 s | no thinking (9 tokens for "say hi"), still 5x slower on CPU |
| qwen3.5:2b | 2.7 GB | 32/42 | 7/20 | 1.7 s | acts on room talk |
| lfm3:1.7b | 1.1 GB | 29/42 | 9/20 | 1.5 s | wrong actions: music louder for "lower the music", lights on for "shut everything off" |
| granite4:3b | 2.1 GB | 27/42 | 7/20 | 0.9 s | |
| bonsai-2:2b | 0.9 GB | 25/42 | 11/20 | 4.5 s | ternary weights are slow on llama.cpp's CPU path |
| bonsai-2:4b | 1.6 GB | 22/42 | 15/20 | 10.9 s | writes tool calls as text |
| qwen3.5:0.8b | 1.3 GB | 16/42 | 12/20 | 1.3 s | describes its tools instead of calling them |
| gemma4:e2b | 4.6 GB | - | - | - | does not load in Ollama 0.40.13 ("Gemma4Assistant requires ctx_other") |

- Nothing smaller beats Qwen3 4B instruct yet; the small ones err by acting, which is worse than "didn't catch that".
- The node's i7-8700T has about a sixth of the M4 Pro's memory bandwidth, which bounds token speed: expect
  several seconds per answer there for a 4B model. Measure on the node before turning `llm-url` on.
- In the "heard" set, the language model adds little over rules: "Oh, I'm home." (welcome home), a reply to
  "Why is your name Darby?", a joke for "Do something."; the rest is rightly ignored either way.

## Chat model on the cluster node (2026-11-22, i7-8700T, Ollama 0.40.15, 4 threads, chat prompt without tools)

Open talk for `chat-url` ("How are you feeling?", "Give me a cookie recipe."): a short butler prompt, no tools,
streamed. The time is from the request to the end of the first sentence, after a warm-up.

| Model | Writes | First sentence | Notes |
|---|---|---|---|
| gemma4:e2b (`think: false`) | 8.5-9.3 tok/s | 1.2-1.8 s (once 3.3 s) | chosen; short and polite, keeps the thread, asks back, invents no actions |
| qwen3:4b-instruct | 5.7 tok/s | 0.9-5.6 s | the warmest, but long first sentences, and it says it did things ("I've turned the lights down") |
| lfm2.5:8b (MoE, 1.5B active) | 13 tok/s | 1.7-4.4 s | thinks aloud unless an empty think block is forced, reads prompts slowly (1.4 s), loses the thread |

- Without `num_thread` llama.cpp uses all 8 cores of the node, the pod's 4-CPU limit throttles it, and every
  model wrote 1.2 tok/s. `chat-threads` sends the thread count with each request.
- With thinking on, Gemma 4 thinks for about 30 s before its first word.
- Loading the model takes over a minute: `keep_alive: -1` keeps it loaded.
- Prompt cache (22 Nov, 341-token prompt): a new question after the same system prompt read all of it again in
  1.5-2.0 s (`n_swa = 512` in the Ollama log: Gemma 4's sliding-window attention keeps no cache for a prompt cut
  short). A request that extends the last one read only its new tokens: the same question again 0.16-0.24 s, the
  next turn of a conversation 0.40 s, a first question after a base read ahead (the system prompt and three
  example exchanges, ending with the last example) 0.21-0.24 s, and the base read again after a conversation
  0.19 s.
- Prompt cache again (23 Nov, Ollama 0.40.15): Ollama rolls back to the end of a recent prompt, not to any shared
  start. With the base read ahead, a request after a stopped run of its first words (1 to 64 tokens written) read
  its 460-token prompt in 0.27-0.47 s; a new question that shares only the system prompt still read it all
  (1.8 s). A closed stream stops Ollama at once (from inside the cluster; `kubectl port-forward` adds about 1 s).
- End of speech to first sound: about 0.64 s end-of-turn wait, 1.2-1.8 s to the first sentence, 0.45 s for the
  Sonos to start. A cached lead-in ("Hmm.") goes out after about 1.1 s.

## Name matching (2026-09-24, whisper-base, `say` voices, 44 utterances with the user's names)

| Approach | Names right | Per utterance |
|---|---|---|
| plain | 15/44 | 704 ms |
| vocabulary prompt, 79 / 149 / 222 tokens | 21 / 23 / 25 | 931 / 1155 / 1351 ms |
| plain + sound-alike matching against known names | 33/44, 0 wrong | 691 ms |

## Kokoro TTS (English voice `am_onyx`), 2026-10-10

Kokoro-FastAPI CPU v0.2.4, a sentence synthesized whole (raw PCM, streamed but delivered at the end):

| Where | Threads / CPUs | "It's 4 degrees and rain in Oslo, sir." | departures sentence (4.6 s of audio) |
| --- | --- | --- | --- |
| M4 Pro, Docker | default / 6 | ~0.4 s | ~0.6 s |
| i7-8700T node, Kubernetes | 8 (PyTorch default) / 2 | 18 to 26 s for short whole answers | - |
| i7-8700T node, Kubernetes | 4 / 4 | 2.6 s | 3.6 s |

PyTorch starts one thread per node core; set `OMP_NUM_THREADS` to the CPU limit. With `speech-cache`, fixed
sentences cost nothing after the first time and a lead-in plays while the data sentence is synthesized:
on the Mac, first audio 0.2 to 0.4 ms after transcription for weather, a joke and departures.

## Whisper window on real satellite recordings, 2026-10-10

`whisper_window` on five Voice PE recordings (whisper-base, Metal): the full window took 378 to 498 ms and gave
sane text; `3/10` took 160 to 607 ms and turned one request into "What are you doing?" repeated, another into
"BELL", and "today" into "tonight"; `2/0` changed four of five. The full window is the default since then.


## Speech to text on the Voice PE's utterances, 2026-10-17

156 utterances the engine cut from the living room Voice PE (`target/utterances/utterance-*.wav`, 10 min),
4 CPU threads on an M4 Pro. Reference: whisper-large-v3-turbo (mlx, Metal). "Same intent": of the 94
utterances whose reference parses to a request, how many parse to the identical intent (light and scene
targets compare the raw text, so this undercounts for every system alike). Others with
`examples/stt_eval.rs` (the engine's Whisper) and sherpa-onnx 1.13 (int8 models); scored with `examples/stt_score.rs`.

| System | WER | Same intent | Median | p90 |
|---|---|---|---|---|
| whisper-base, candle f32, full window (the engine today) | 58% | 58/94 (62%) | 558 ms | 632 ms |
| whisper-base, sherpa-onnx int8 | 51% | 61/94 (65%) | 90 ms | 146 ms |
| moonshine-tiny | 77% | 30/94 (32%) | 13 ms | 32 ms |
| moonshine-base | 64% | 36/94 (38%) | 21 ms | 39 ms |
| parakeet-tdt-0.6b-v2 | 43% | 67/94 (71%) | 70 ms | 151 ms |
| zipformer streaming en 2023-06-26 (after the last frame) | 73% | 38/94 (40%) | 7 ms | 8 ms |

- The cluster's engine takes 3.3 s median for the same Whisper (the logs, 63 utterances), about 6x the Mac;
  at that ratio Parakeet would take about 0.4 s there.
- Parakeet's errors against the reference are partly the reference's: it heard "Pause the music", "Tell me
  a joke" and "next bus to Majorstua" where large-v3-turbo wrote "Pulse the music", "The mid-joke" and "next
  best to Majora". On room noise it returns nothing, where the engine's Whisper writes whole sentences ("I'm
  going to play a little bit more"). It writes numbers as words ("thirty percent").
- Moonshine returns nothing for many of these recordings (its own test file works; the level is not the cause).
- The streaming zipformer keeps up easily (real-time factor 0.02) but is the least accurate after Moonshine.

## Smaller Parakeet models, 2026-10-31

The same 156 utterances (595 s of audio, 3.8 s on average) through the engine's own `Parakeet` load and
transcribe path, M4 Pro CPU, scored with `examples/stt_score.rs`. The original reference file was gone, so it
was rebuilt with mlx-whisper large-v3-turbo (English forced). The new reference loops on some noise
recordings and finds 93 requests instead of 94, so every WER here is 53-56% and only the comparison between
rows holds. The 0.6B v2 took 189 ms median here, not the 70 ms in the table above; two runs agreed, and 66 ms
per second of audio matches the wake word check's timings, so the older figure is likely wrong.

| System | WER | Same intent | Median | p90 | ms per s of audio |
|---|---|---|---|---|---|
| parakeet-tdt-0.6b-v2 (the engine), 4 threads | 54% | 73/93 | 189 ms | 445 ms | 66 |
| parakeet-tdt-0.6b-v2, 3 threads | 54% | 73/93 | 236 ms | 559 ms | 85 |
| parakeet-tdt-0.6b-v2, 2 threads | 54% | 73/93 | 330 ms | 796 ms | 119 |
| parakeet tdt 110M transducer, 4 threads | 55% | 70/93 | 50 ms | 136 ms | 18 |
| parakeet tdt 110M transducer, 2 threads | 55% | 70/93 | 111 ms | 315 ms | 41 |
| parakeet tdt_ctc 110M, CTC, 4 threads | 56% | 64/93 | 46 ms | 107 ms | 16 |
| parakeet tdt_ctc 110M, CTC, 2 threads | 56% | 64/93 | 81 ms | 176 ms | 28 |
| parakeet-tdt-0.6b-v3, 4 threads | 53% | 71/93 | 191 ms | 479 ms | 68 |

- The 110M transducer is 3.7x faster for three fewer requests understood. It acted on noise twice (the 0.6B v2
  five times) but returned nothing for 40 utterances (v2: 32), and sometimes writes a garbled sentence on TV
  noise where v2 stays silent. It writes "Jervis" more often (9 of 11 wake names close to Jarvis, v2 10).
- CTC decoding gives fragments ("shouldition") and loses 9 requests for little speed; v3 is no better in
  English.
- Fewer threads are no lever: v2 at 2 threads is 1.8x slower.
- Models: k2-fsa/sherpa-onnx release `asr-models`, `sherpa-onnx-nemo-parakeet_tdt_transducer_110m-en-36000-int8`
  (108 MB) and `sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8` (104 MB); the Hugging Face repos with
  those names are empty, while the engine fetches from Hugging Face today. v3:
  `csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8` (670 MB).
- The name in the wake word (`examples/wake_text.rs`, 66 recordings with a wake score of at least 0.5, the
  engine's own check): the 0.6B v2 heard it in 59, the 110M in 50 ("Hey Jonas", "Hey Jefferson", "Okay
  Jerusalem"). Since 2026-10-31 the engine transcribes requests with the 110M and keeps the 0.6B v2 for that
  check (`parakeet-wake-repo`), which runs while the request is still being spoken.
- That check by thread count (2026-11-21, M4 Pro, the 12 recordings in `target/testset/runs`, the second pass
  of `THREADS=<n> PARAKEET=<0.6B v2> examples/wake_text.rs`, median per wake word): 403 ms at 1 thread, 214 ms
  at 2, 121 ms at 4, 91 ms at 6. In the cluster at 6 threads it took 248 ms (p50, 546 checks in 3 days). It
  runs on a thread of its own with `wake-check-threads` (4), so it no longer holds up the request's draft. The
  music pauses only once the check is done, so 4 keeps it near its time at 6 threads (2 would take about 0.6 s
  on the cluster), and on 6 cores 2 stay free for the draft.

## End to end in the cluster with Parakeet, 2026-10-17

Requests spoken by Home Assistant's Piper voice on the living room Sonos, heard by the Voice PE, answered on
the same Sonos (image 0.0.1792247630, 4 CPUs). From the engine log: `spoken ... after_speech` (end of speech
to the first answer audio) and `answer heard on the device` (announcement to the device's microphone
hearing the answer).

| | Whisper base (12-17 Oct, real use) | Parakeet |
|---|---|---|
| End of speech to answer audio, fixed answer | 3.3 s median | 0.24 s (acted at the 0.24 s pause), 0.64 s otherwise |
| Answer with a live number (Kokoro) | 5-6 s | 2-4 s, then cached for the frequent shapes |
| Announcement to sound in the room | | 0.41 s (5 answers, 0.41-0.49 s) |

So a cached answer is heard about 0.65-1.05 s after the end of speech. The synthetic voice through a speaker
was misheard often (9 of 20: "Stop the camera.", "Set a towel for 10 minutes", "Tell me a fact."); the
benchmark above on real recordings is the better guide to accuracy. Hotwords (sherpa-onnx contextual biasing,
with a `bpe.vocab` made from `tokens.txt`) and snapping unknown requests to catalogue phrases by sound key
did not help on reverberant noisy command recordings, so neither is used.

## The name in the wake word, 2026-10-17

`examples/wake_text.rs`: Parakeet on the 1.5 s before the wake word's peak score and 0.2 s after,
in the 138 Voice PE runs in `target/utterances` (about 120 ms each on an M4 Pro). Of the 70 runs where
`hey_jarvis` scored 0.5 or more, 63 had "Jarvis" or a close spelling ("Jarris", "Jervis"). Of the other
seven, two or three were the TV ("That's my parents.") and three or four were real requests heard
without the name ("Hey Joe's, what's the time today?", "Stop the music."). So the check is no gate
for requests (it would drop about one real wake in twenty); it only decides whether an unrecognised
request gets "didn't catch that" or silence.

## Answer latency against a fake Home Assistant, 2026-10-18

`scripts/latency-bench`: eight requests, each a real "Hey Jarvis" from a Voice PE recording followed by a
macOS voice, played by the fake satellite to an engine on the Mac (cluster settings, Kokoro in Docker). Home
Assistant is a stand-in that reads from the real one and answers each service call after as long as the
cluster's log shows it taking (a Hue light call 0.6-0.65 s, a phone notification 0.35 s), without making
it. End of speech to the first answer audio (`spoken ... after_speech`), median of rounds 2-4 (round 1
renders what the seed cache lacked):

| Request | main (999724d) | Home Assistant calls queued, more early drafts |
|---|---|---|
| Turn off the kitchen lights. | 1250 ms | 240 ms |
| Initiate lockdown. | 1999 ms | 268 ms |
| Stand down. | 686 ms | 285 ms |
| Where is my phone? | 1037 ms | 273 ms |
| Put the weather on the TV. | 640 ms | 240 ms |
| What's the temperature in the living room? | 656 ms | 254 ms |
| Set a timer for five minutes. | 240 ms | 240 ms |
| Good night. | 1312 ms | 294 ms |

- Writes that nothing waits on (lights, scenes, the phone's ring, pausing and resuming music) go to a queue
  on a thread of their own, in order; a failure is said afterwards ("Sorry, I couldn't reach Home
  Assistant."). Both builds made the same calls in the same order.
- Complete requests act at the 0.24 s pause: lights with what they switch said last, a level or colour,
  the TV screens, finding the phone, a room's temperature, the routines and party mode.
- Each sentence's opening silence (50-90 ms from Kokoro) is cut to 10 ms; this is not in the numbers above,
  which end at the first audio sent.
- Ending an utterance after 0.48 s of quiet instead of 0.64 s was measured and left out: 23 of the 156
  recorded utterances (15%) hold a pause of 0.48-0.56 s, which would cut them in two.
- The Mac is faster than the cluster's CPU, but none of these steps is CPU bound; the Sonos still adds about
  0.4 s before the answer is heard.

## Kokoro in the engine, 2026-10-18

`examples/kokoro_speed.rs` on an M4 Pro: sherpa-onnx 1.13.8 with sherpa-onnx's export of Kokoro v1.0 (the model
Kokoro-FastAPI runs, voice `am_onyx`, speaker 17), 4 threads, against Kokoro-FastAPI 0.2.4 in Docker limited to
4 CPUs (`docker update --cpus 4`). Time to the whole sentence, and seconds of audio per second of work:

| Sentence | In the engine, f32 | In the engine, int8 | Kokoro-FastAPI |
|---|---|---|---|
| It's 23 degrees in the living room, sir. | 581 ms, 4.5x | 1983 ms, 1.3x | 740 ms, 3.7x |
| Okay, the kitchen lights are off. | 479 ms, 4.1x | 1570 ms, 1.3x | 694 ms, 3.2x |
| 37 seconds left on the 1 minute timer. | 662 ms, 4.5x | 2179 ms, 1.4x | 899 ms, 3.6x |
| It's 5 degrees and partly cloudy in Oslo, with a high of 13. | 829 ms, 4.9x | 2711 ms, 1.5x | 1080 ms, 3.8x |
| Today it ranges from 36 øre to 2.10 kroner. | 837 ms, 4.8x | 2872 ms, 1.4x | 998 ms, 3.8x |
| The next tram is the 18 to Rikshospitalet, in 4 minutes. | 753 ms, 4.6x | 2708 ms, 1.3x | 989 ms, 3.9x |

- f32 in the engine is 16-31% faster than the server on the same CPUs, and needs no Python sidecar (1.7 GB
  resident in the cluster). The int8 model is about three times slower on a CPU; the engine uses f32.
- Pronunciation differs: sherpa-onnx uses its lexicon and espeak-ng, Kokoro-FastAPI its own G2P, so the two
  voices' speech caches are kept apart (`kokoro-onnx-am_onyx`).
- Measured on the Mac only; the cluster's x86 CPUs may rank the two differently.
- Weather and electricity prices fetched ahead (every 4 minutes while idle): "What's the weather like?" was
  ready 0.4 ms after the request instead of opening with a lead-in of 1.9-2.4 s (the lead-ins' length in the
  speech cache, with their trailing silence).

## Norwegian groceries, 2026-10-18

`examples/grocery_eval.rs`: 209 items (Norwegian groceries and everyday items), each said by macOS's Norwegian
voice Nora, either inside "Add ... to the shopping list." in an English voice or by itself, as after "What should
I add?". "Heard right": the transcript names the item as written; "on the list": what `groceries` makes of it.
M4 Pro, 4 threads.

| Listener | Said | Heard right | On the list right | Time |
|---|---|---|---|---|
| Parakeet (the engine's) | in a sentence | 2% | 34% | 186 ms |
| Parakeet | by itself | 3% | 21% (with the first matcher) | 74 ms |
| Whisper small, told Norwegian | in a sentence | 2% | 9% (with the first matcher) | 484 ms |
| Whisper base, told Norwegian | by itself | 7% | 39% (with the first matcher) | 84 ms |
| Whisper small, told Norwegian | by itself | 15% | 57% | 299 ms |

- So the engine hears an item said by itself (the list open after an add) with Whisper small in Norwegian, and
  maps every item to a Norwegian grocery by its English word or by sound; in a whole English sentence only the
  mapping helps.
- The matcher spells both languages alike ("kj"/"sh", "j"/"y") and weighs the consonants: "Gråvbru" is Grovbrød,
  "Lumpa" Lompe, "Gottere" Godteri. Below a score of 0.7 it also turned "Cola" into Kål, so everyday words that
  sound like groceries are in the list under their own names.
- A synthetic voice saying single words is harder than a person: these are a floor. Misses get "Added ..."
  with what was written, so "undo" takes them back.

## Phonon 31M against Kokoro, 2026-11-21

Gradium's Phonon 31M (`gradium/phonon-31m-en`, Apache 2.0, English, released 2026-10-20) through its own
runtime `ptts` 0.7.1 (f32, NEON), in a `python:3.12-slim` container on the M4 Pro (colima, 6 CPUs), on the
sentences of `examples/kokoro_speed.rs` plus two persona lines. Kokoro: `kokoro_speed` natively on the same Mac,
4 threads, sherpa-onnx 2.0.1. First audio is from the request to the first streamed chunk; Kokoro does not
stream, so its first audio is the whole sentence.

| | First audio p50 | Whole sentence p50 | Audio per second of work |
|---|---|---|---|
| Phonon 31M, 4 threads (6 male voices) | 6.6-8.2 ms | 204-254 ms | 16.1-17.2x |
| Phonon 31M, 6 threads | 6.8-8.4 ms | 209-249 ms | 16.4-17.3x |
| Kokoro `am_onyx`, 4 threads | 460-760 ms | 460-760 ms | 4.1-4.4x |

What Whisper base hears back (`examples/stt_eval.rs`):
- Phonon says every number in all six voices (Edwin, Toby, Preston, Miles, Hugh, Sir Bramwell). Four voices add
  a syllable after "13" at the end of a sentence ("13-ter", "13 deaths"); Toby, Miles and Preston do not.
  "øre" comes out as "year" or "or", and Rikshospitalet is garbled, as with Kokoro.
- Kokoro on sherpa-onnx 2.0.1 drops every number and "degrees" ("It's in the living room.", "Seconds left on
  the minute timer.", "The next tram is the two in the..."): the bug #109 reverts.
- The user picked Hugh by ear.

On the cluster's node (x86 with AVX, 8 CPUs, the engine running beside it), a pod limited to 6 CPUs, Hugh at
temperature 0, eight answer sentences:

| Weights, threads | First audio p50 (max) | Whole sentence p50 (max) | Audio per second of work |
|---|---|---|---|
| f32, 4 | 79 ms (130) | 1092 ms (1680) | 3.2x |
| f32, 6 | 56 ms (96) | 907 ms (1407) | 4.0x |
| int8 (q8), 4 | 47 ms (85) | 792 ms (1418) | 4.5x |
| int8 (q8), 6 | 53 ms (72) | 788 ms (1056) | 4.9x |

Kokoro in the cluster takes about 2 s before the first sound of a sentence not rendered ahead (Loki, 14-21 Nov).
In the engine on the M4 Pro (`PHONON=Hugh kokoro_speed 4`): 4-8 ms to the first audio, 75-153 ms per sentence,
about 34x real time, against 456-764 ms for Kokoro.

One sentence keeps a sound after its last number at temperature 0, with f32 and int8 weights and any
`eos_threshold`: "..., with a high of 13." is heard as "1310". Seven other sentences ending in a number are
clean, and the weather's real wording ends in "degrees".

## Ending the turn at the draft, 2026-11-21

Live (Loki): end of speech to the first answer audio is 650 ms at the median, and 640 ms of it is the energy
detector's wait for the end (0.64 s of quiet). Only a draft that `complete_at_once` takes is answered at the
0.24 s pause. `examples/end_turn.rs` runs the detector over each recorded run as the engine does, transcribes
each draft with the engine's Parakeet and marks each pause as the real end or a mid pause (the speaker went
on):

```
cargo run --release -p voice-assistant --example end_turn -- Jarvis target/testset/runs/run-*.wav
```

The test set (`target/testset/runs/`, one day) has 12 runs and 10 requests, of which about 5 are addressed
requests; the rest are the TV, room talk or the speaker's own answer. They hold 10 real ends and 9 mid
pauses: 7 between the wake word and the request, 2 inside a request.

| Rule | Real ends answered at the draft | Mid pauses cut |
|---|---|---|
| `complete_at_once` on `main` | 2 of 10 | 0 of 9 |
| The wider list below | 2 of 10 | 0 of 9 |
| Any draft that parses to a known intent | 3 of 10 | 0 of 9 |

No mid pause in the set parses to a known intent, but 2 mid pauses inside a request are too few to show that
a general rule (any complete intent, without a reason for each) is safe; 23 of the 156 utterances of October
hold a pause of 0.48-0.56 s. So only the list is wider, each intent with a reason in `Intent::meta`: the
TV's status and volume, the shopping list read out, who is home, leaks, the house status, the guest Wi-Fi
and the news. None of these is in the test set, so the gain shows only live: 0.4 s on each such request.
The weather, the power prices, the date, the sun, a scene, the lights' status, undo, the briefing, what is
next and closing the screen still wait, as they often go on ("... tomorrow", "... in Oslo", "... in the
kitchen"). When the speaker goes on after a draft acted on, the longer utterance is a second request. A general
rule waits for a week of requests, with Smart Turn v3.2 and turn-1-mini.

One of the 10 drafts at a real end is misheard as another request than its utterance and is acted on at
once (already so on `main`): `act_on_draft` does not apply the music-by-its-shape fixes that the utterance
gets.

## Hearing a request again, 2026-12-20

The 73 requests the Voice PE recorded from 13 to 20 Dec (`target/testset/utterances`, 24 kHz, as the engine cut
them), each transcribed again with `stt_eval` on an M4 Pro at 4 threads. `PARAKEET=<model>` and `HEAR_AGAIN=1`
(the groceries' Whisper small, int8, told the language is English) pick the model. There is no reference text: the
table counts the 9 requests whose words are known from the other listeners and the room (good night 3 times, I'm
leaving, stop twice, play some music, the weather outside, what about inside).

| Listener | Right of the 9 | Median | Slowest |
|---|---|---|---|
| Parakeet TDT 0.6B v2 int8 (live in the cluster) | 2 | 224 ms | 642 ms |
| Parakeet TDT 110M int8 | 2 | 55 ms | 167 ms |
| Whisper base (candle, full window) | 3 | 545 ms | 1918 ms |
| Whisper small (candle, short window) | 7 | 645 ms | - |
| Whisper small (candle, full window) | 7 | 1793 ms | 6000 ms |
| Whisper small int8, sherpa-onnx (`hear-again`) | 6 | 413 ms | 1702 ms |
| Whisper large-v3-turbo (candle) | 7 | - | - |

Strict: "That's a- Good night." or "Where about inside?" counts as wrong. The sherpa-onnx Whisper misses "Where
about inside?", "That's a good night" and one "Stop!" it hears as "*Spanish*"; it gets every good night said
alone, I'm leaving, play some music, the weather outside and the other stop.

The live text matches the 0.6B's word for word. Whisper writes the TV's speech as other sentences ("I'm going to
go.", "I'm sorry."), so it is not a better listener for everything: only a second opinion on short words said to
the assistant. The sherpa-onnx export marks sounds without words ("(whooshing)", "[INAUDIBLE]", "*Spanish*"),
which the candle build writes as made-up sentences. None of its texts for the TV clips parses to a request that
Parakeet's did not.

## The name in the wake word again, 2026-12-20

`examples/wake_text.rs` on the 591 Voice PE runs in `target/testset/runs` (21 Nov to 20 Dec), M4 Pro, 4 threads. Each
wake word went through the live name check (Parakeet 0.6B v2) and, with `WHISPER=<repo>`, a sherpa-onnx Whisper told
the speech is English; the last columns of the output say whether the engine's rule takes each text as the name. No
person listened to all 591, so the count of real wake words is not known: the two listeners agree on 114, and the
wake words only one of them names read as "Hey Jarvis" in the other ("Hey, Jerusalem." / "Hey, Jarvis.").

| Name check | Wake words named | Time per check |
|---|---|---|
| Parakeet, known spellings (before) | 134 | 32 ms (248 ms median on the cluster) |
| Parakeet, spellings and words near the name | 156 | the same |
| and Whisper tiny.en where Parakeet has no name | 166 | 51 ms more |
| and Whisper base.en instead | 163 | 92 ms more |
| and Whisper small instead | 168 | 342 ms more |

Words near the name (Jarvis only): right after a call ("hey", "hi", "hello"; not "okay" or "good"), a word that starts with the name's sound (J, D, G, C for Jarvis) and is
at least half like it by `names::similarity`; anywhere, one at 0.8 or more. None of the 608 name checks without the
name in Loki (13-20 Dec, mostly the TV) has one. A lower bound after the call would take "Hey darkness" (0.38); 0.55 would keep out "Hey Chris" and "Hey Jamie"
(0.5), never heard in those checks, but lose 9 real wake words ("Hey Jerus.", "Hey Darmus."). Letting Whisper write
more than its default 6 tokens a second named no more wake words and made the slowest check 1 s instead of 67 ms.
Whisper's text gets neither Parakeet's everyday words for the name ("Hey Jerry.") nor names half like it after a
call ("Hi, James.", "Hey Chris."), since Whisper writes names as they are; only words at 0.8 count. That costs one wake
word ("Hey, Jar is stuck."). Of the 425 wake words neither listener names, Whisper wrote the name in none.
Whisper alone names fewer wake words than Parakeet (tiny.en 137) but different ones: "Page orders.", "Pedro is." and
"The HR is stopped." are "Hey, Jarvis.", "Hey, Jarvis." and "Hey Jarvis stop!" to it. The cluster is about 8 times
slower than the M4 Pro for Parakeet, so Whisper small would take about 2.7 s there, over the 1.5 s a near miss waits.
