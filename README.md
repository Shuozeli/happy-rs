# happy-rs

A Rust replacement for [`happy-cli`](https://github.com/slopus/happy) (Happy Coder): the per-session
wrapper, daemon and agent runners that connect Claude Code, Codex, Gemini/ACP, OpenClaw and Agy to the
Happy mobile app. It speaks the same encrypted protocol as the TypeScript CLI, so it works with the
hosted relay and the app unchanged, and it can swap with the TS CLI/daemon in either direction.

## Why

The Node wrapper re-reads each session's full Claude transcript every 3 seconds. Memory and CPU grow
with transcript length: one 209 MB transcript drove a single session to 3.8 GB RSS, and 37 sessions on
one machine held ~18 GB. happy-rs tails transcripts incrementally and has no GC heap.

| | happy-cli (Node) | happy-rs |
|---|---|---|
| Transcript scan | full re-read + parse every 3 s | tail from byte offset, file notifications |
| Memory per session | 50–80 MB baseline, grows with transcript | ~13 MB active, ~5 MB idle |
| Idle CPU | up to 70–95% on large transcripts | ~0 (9 CPU-seconds in 5.5 h) |

## Status

Feature-complete port, verified by conformance tests against the TS implementation (golden diffs,
cross-language crypto vectors, a JS-vs-Rust Socket.IO wire diff) and end-to-end runs with real agents.
Still in progress: full mobile-app parity check, long side-by-side soak, daemon-default rollout. See
[`GOAL.md`](GOAL.md).

## Crates

| Crate | Replaces |
|---|---|
| `happy-protocol` | wire types, both encryption variants, key wrap, cuid2 (`happy-wire`) |
| `socketio` | Socket.IO v4 client: polling + websocket upgrade, reconnection, binary, recovery |
| `happy-client` | REST, auth/QR, session & machine sockets, RPC, outbox, catch-up |
| `claude-agent` | Claude Agent SDK: control protocol, typed messages, hooks, in-process MCP |
| `session-mappers` | agent events → Happy session envelopes |
| `happy-transcript` | incremental transcript tailer |
| `agent-runtime` | message queue, permission engine, sandbox |
| `happy-claude` | Claude sessions: local/remote modes, switching, scanner, offline start |
| `happy-codex` / `happy-acp` / `happy-openclaw` / `happy-agy` | the other agents |
| `happy-daemon` | daemon with a TS-compatible control API, spawn/supervise, install, doctor |
| `happy-tui` | terminal displays |
| `happy-rs` | the binary |

## Build & use

```sh
cargo build --release
./target/release/happy-rs auth login
./target/release/happy-rs claude          # or codex, gemini, acp, openclaw, agy
./target/release/happy-rs daemon start
```

Credentials and state live in `~/.happy` (override with `HAPPY_HOME_DIR`), in the same format as the TS
CLI. Some conformance tests need a checkout of the TS repo (`HAPPY_ROOT`, default `~/projects/happy`)
and skip otherwise.

## Docs

- [`DESIGN.md`](DESIGN.md): architecture
- [`docs/PROTOCOL.md`](docs/PROTOCOL.md): wire spec
- [`docs/FRAMEWORKS.md`](docs/FRAMEWORKS.md): build-vs-adopt inventory

## License

MIT. Ported from happy-cli (MIT, © Happy Coder Contributors).
