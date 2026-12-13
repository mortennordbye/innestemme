# AGENTS.md

Guidance for coding agents (Claude Code and others) working in this repository.

## Commands

| Task | Command |
| ---- | ------- |
| Build (Mac, Metal) and download models | `make setup` |
| Build | `cargo build --release -p voice-engine -p voice-client` |
| Test | `make test` (`cargo test --workspace`) |
| Lint | `make lint` (`cargo clippy --workspace --all-targets -- -D warnings`) |
| Format | `rustfmt --edition 2021 <changed files>`; a plain `cargo fmt` also rewrites a few hand-formatted spots |
| Run the assistant locally | `make ollama`, then `make assistant` (settings in `config.local.yaml`) |
| Work against the real Voice PE | scale the cluster engine to zero, `make piper`, then `make satellite` (settings in `config.satellite.yaml`, log in `target/satellite.log`, wavs in `target/utterances`); scale it back to one afterwards |
| Voice PE firmware | `make firmware`, then `DEVICE=<ip> make firmware-flash` (official release plus `firmware/voice-pe.patch`) |
| One home request without audio | `cargo run -p voice-assistant --example home -- "what's on the shopping list"` |
| Language model accuracy and latency | `cargo run --release -p voice-assistant --example llm_eval -- http://127.0.0.1:11434/v1 qwen3-voice:4b-instruct` |
| Wake word scores of recordings | `cargo run --release -p voice-assistant --example wake_score -- hey_jarvis target/utterances/run-*.wav` |
| What Parakeet hears in each wake word | `cargo run --release -p voice-assistant --example wake_text -- hey_jarvis target/utterances/run-*.wav` |
| Which pauses end a request (drafts acted on at once) | `cargo run --release -p voice-assistant --example end_turn -- Jarvis target/testset/runs/run-*.wav` |
| Party mode from the Mac's microphone | `set -a; . ./.env; set +a; cargo run --release -p voice-engine --example party -- normal 60` (or `fast`, `relaxed`) |
| Answer latency against `main` | `scripts/latency-bench/` (fake satellite and Home Assistant; steps in `docs/development.md`) |
| Text rules and word filters against `main` | `scripts/corpus/fetch.sh` (weekly: it adds to the corpus), then `scripts/corpus/compare.sh` (every heard text; steps in `docs/development.md`) |
| Container image | `docker build .` |

## Layout

- `crates/voice-proto/` — wire format for the UDP audio protocol
- `crates/voice-rt/` — real-time plumbing: jitter buffer, histograms, allocation guard, thread pinning
- `crates/voice-codec/` — PCM packets and the Mimi codec
- `crates/voice-engine/` — the server: transport, pipeline, assistant worker, ESPHome satellite bridge, settings
- `crates/voice-assistant/` — speech-to-text, wake word, intent rules, language model client, skills, speech output
- `crates/voice-esphome/` — ESPHome native API client (plaintext and Noise)
- `crates/voice-client/` — test client: tone, wav or live microphone
- `crates/voice-bench/` — benchmark tool; results in `docs/benchmarks.md`
- `docs/` — how it works, the Voice PE, deployment, development, benchmarks; the README is the overview. A change
  that alters behaviour, a setting or a command updates the page that describes it.

## No AI traces

Nothing an agent writes may say or show that an AI was involved. This covers commit messages, commit authors,
branch names, tags, pull request and issue titles and bodies, review comments, code comments, docs, the README
and every other file. Specifically, never write:

- Trailers of any kind that name an agent or tool, in any letter case: `Co-authored-by:`, `Co-Authored-By:`,
  `Assisted-by:`, `Generated-by:`, `Signed-off-by:` or `Reviewed-by:` naming Claude, Anthropic, Codex, OpenAI,
  ChatGPT, Copilot, Gemini, Cursor, Jules, Devin, Aider or any other assistant.
- Session or product links and ids: `Claude-Session:`, `claude.ai/...` links, `https://claude.com/claude-code`,
  "Generated with [Claude Code]", "Created with Codex" and the like, as a footer or anywhere else.
- Emoji that signal automation: no 🤖, and no ✨ or similar "generated" markers.
- Phrases such as "made by Claude", "written by AI", "AI-generated", "AI-assisted", "as an AI", "I (Claude)"
  or "this change was generated", in any file, message or comment.
- Agent identities in git: never set an agent's name or an address like `noreply@anthropic.com` as author or
  committer. Commits use the repository owner's configured git identity.
- Agent-named branches (`claude/...`, `codex/...`, `copilot/...`): name branches after the change instead.

If a tool or harness adds any of this by default (a commit trailer, a PR footer, a session link), remove it
before committing or posting; that default does not apply here. CI rejects the unambiguous markers (trailers, session
links, "generated with" or "made by" an agent, 🤖, agent identities) on pull requests and on pushes to `main`;
wording such as "AI-generated", and code, docs and PR bodies, are only guarded by this rule. Removing a trace afterwards means rewriting published history.

## Conventions

- New skills get rules in English and Norwegian (their own module, or one in `intent/`), a step in
  `intent::rules` (the order of the steps is part of the logic), a language model tool in `llm.rs` when phrasing
  varies, and a case in `examples/llm_eval.rs`. Keep tool descriptions short: every token is in every request and
  slows answers on a CPU. A test fails when a tool has no handler in `tool_to_decision`.
- A new `Intent` variant does not compile until its arm in `Intent::meta` (`intent/meta.rs`) is written: its
  catalogue skill id, whether it only reads (the web page answers it for real), its lead-in, whether a draft that
  is one is acted on at once, and whether its result is heard, so it needs no spoken answer.
- A skill's parser, wording and Home Assistant calls live in its `voice-assistant` module. The engine
  (`voice-engine/src/assistant/`) keeps only what needs the conversation or engine state (hush, undo, party,
  speech, `Conversation`): a Home Assistant skill returns a `skill::Done` and the worker applies it.
- Every skill also gets an entry in `voice-assistant/src/catalogue.rs` (what it does, its data source, the
  services it calls, example phrases), with the same id as its `Intent::meta` skill. The `web: true` page shows that
  catalogue, and its tests parse every example, so a phrase listed there must reach the skill.
- English answers are written plainly ("Okay, the kitchen lights are off."). `persona.rs` turns them into the
  JARVIS style ("sir", openers, remarks) when `honorific` is set, so do not put "sir" or butler wording in a
  skill's own answers. Openers it rewrites: "Okay, ...", "Sorry, ...". New remarks go in its `QUIPS` table.
- Speech is pre-rendered where possible (`speech_cache.rs`): keep fixed wording in sentences of their own and put
  live data (numbers) in its own sentence, so only that sentence is synthesized. A new slow skill gets a lead-in
  (`LEADS_*` in `intent/meta.rs`, listed in `LEADS`).
- Focus is English for now; Norwegian comes later.
- Personal values (addresses, Home Assistant URL and token, names) belong in `config.local.yaml` or `.env`, both
  git-ignored, never in code, tests or docs.
- Comments state constraints and reasons, not what the next line does.
- Say so before anything plays on real speakers.
- Never commit secrets or credentials.
- `target/` holds data next to the build output: recordings (`utterances`, `testset`), `corpus`, `replay` and the
  logs. Never run a plain `cargo clean` or `rm -rf target`; free space with `make clean-build` (dev build and the
  corpus builds). A worktree under `.claude/worktrees` builds its own target, so remove it when its work is merged.
- Disk space: `scripts/target-guard.sh` removes a build profile once it passes 8 GB: `make test` and `make lint`
  check `target/debug`, `make build` checks `target/release`, `make guard` both. Plain `cargo` commands skip it, so
  run `make guard` after a session of them. `scripts/corpus/compare.sh` removes its 3.5 GB of build trees when it is
  done. A model or Docker image pulled for a one-off test is removed afterwards.
