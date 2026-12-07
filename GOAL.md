# GOAL: happy-rs, a complete Rust replacement for happy-cli

## Why
The Node happy-cli wrapper uses too much memory. On one dev host, 37 `happy claude` processes held about 18 GB of 47 GB, and a single session reached 3.8 GB. Each process's memory grows with its transcript size, and some processes sit at 70–95% CPU around the clock.

## Goal
Replace **all of `packages/happy-cli`** with Rust, **end to end, with every feature**. This is not a "lite" version or an MVP.

It must be byte-compatible with the hosted Happy relay (`api.cluster-fluster.com`) and the Happy mobile app. It must also be able to swap places with the TS CLI and daemon in either direction.

## Scope
- **In:**
  - All agents: claude, codex, gemini/ACP, agy, openclaw
  - Local (terminal) and remote modes, and switching between them
  - Daemon: control API, spawn and supervision, install, doctor
  - Auth: QR/web login and `connect`
  - TUI, resume, sandbox command
  - Every RPC: permission, abort, kill, switch, bash, file operations, ripgrep, difftastic, goal-action
  - Attachments, push notifications, usage reports, offline mode
- **Out:** `happy-server` (we keep using the hosted relay) and `happy-app` (mobile).

## Targets
- **Memory:** under 20 MB RSS per session, no matter how big the transcript gets.
- **CPU:** close to 0 when idle. No polling that grows with transcript size.
- **Behaviour:** every feature matches happy-cli, checked by conformance tests.

## Decisions (2026-12-06)
- We build our own complete frameworks wherever Rust has no equivalent. No "lite" versions.
- We adopt `rmcp` (MCP) and `agent-client-protocol` (ACP), since those come from the spec owners.
- We adopt standard infrastructure: tokio, reqwest, axum/hyper, tokio-tungstenite, rustls with ring, RustCrypto, serde, clap, ratatui with crossterm, notify, sysinfo, tracing.

## Frameworks to build
| # | Crate | Replaces | Status |
|---|---|---|---|
| F1 | `claude-agent`: full Rust Claude Agent SDK (all 37 control subtypes, typed messages, hooks, in-process SDK MCP servers, every Options field) | `@anthropic-ai/claude-agent-sdk` | **core done 2026-12-06**: all Options (argv/env/initialize byte-identical to TS SDK across 16 option sets), typed SDKMessage (32 types + forward-compat), all control methods, hooks, in-process SDK MCP tool servers, elicitation/user-dialog/token-refresh callbacks, cancel, single-turn prompts, exit errors; live vs real claude (MCP tool + hook + can_use_tool). F1b (SDK session utils: list/fork/rename/tag sessions, sessionStore, startup(), resolveSettings) is **not needed for parity**: happy-cli imports only `query()` + types from the SDK (checked 2026-12-06); the daemon's fork/rewind RPCs are its own code, already ported |
| F2 | `socketio`: full Socket.IO v4 client (polling and websocket with upgrade, reconnection, binary, namespaces, connection-state recovery, volatile emits, offline buffering) | `socket.io-client` | **done 2026-12-06**: polling + ws + upgrade, reconnection/backoff, binary, namespaces, recovery, acks/timeouts/retries, volatile, offline buffers, cookies, maxPayload; 22 tests vs real Node socket.io 4.8.3; JS-vs-Rust one-to-one diff harness (13 scenarios, client trace + server wire, `cargo test -p socketio --test diff`) all MATCH; live relay OK on ws-only and polling→ws (12.7 MB RSS) |
| F3 | `happy-protocol`: wire types, both encryption variants, key wrap, blob keys, cuid2, mode hash | `happy-wire`, `api/types.ts`, `encryption.ts` | **done 2026-12-06**: 20 tests incl. TS→Rust vectors + Rust→TS verify; live relay decode (1,903 msgs, 21 metadata, 20 agentStates, machines) round-trips exactly |
| F4 | `happy-client`: REST, auth/QR, session and machine sockets, CAS updates, RPC registry, outbox, catch-up, offline mode | `api/*` | **done 2026-12-06**: config/persistence (TS-identical files, settings lock, daemon lock, sessions.json), REST + terminal QR/web auth, session & machine sync clients (smart reconnect, CAS, RPC, outbox, catch-up, archive, keepalive, usage, attachments, flush), push; e2e vs real happy-server (standalone/PGlite) for legacy + dataKey |
| F5 | `session-mappers`: Claude, Codex, ACP, Agy and OpenClaw events to Happy envelopes | the `*sessionProtocolMapper.ts` files, adapters | **Claude done 2026-12-06**: mapper + SDK->log converter, golden-tested vs TS (64 cases) and 18,270 real transcript lines identical; Codex/ACP/Agy/OpenClaw mappers todo |
| F6 | `codex-app-server`: stdio JSON-RPC client for `codex app-server` | `codexAppServerClient.ts` | **done 2026-12-06** (`happy-codex`): app-server client, runner, mapper; golden vs TS (44 cases, 502 outputs) + ~23.9k real outputs from ~/.codex rollouts identical; real codex e2e passed; daemon fork/rewind/duplicate RPCs wired; `happy-rs codex` |
| ACP | `happy-acp` (gemini + generic ACP) | `agent/acp/*`, `gemini/*` | **done 2026-12-06**: own JSON-RPC layer (official crate's transport re-encodes/drops fields the app sees) with schema checked vs official crate; golden vs TS (617 comparisons + 8 backend scenarios); real opencode ACP turn e2e passed; real gemini blocked by Google account deprecation (fails identically in TS); `happy-rs gemini|acp|connect gemini|mcp-bridge` |
| F7 | `openclaw`: client for OpenClaw's websocket protocol and auth | `openclaw/*` | **done 2026-12-06** (`happy-openclaw` + `happy-agy`): device auth, socket, backend, runner; golden vs TS (auth 32, events 38, envelopes 35, socket 56, backend 20; agy args/store/backend 99) + runner tests vs local server; real agy e2e passed; real OpenClaw gateway e2e passed (openclaw 2026.2.25, the release the TS client targets, with a fake OpenAI-compatible model: turn -> text -> turn-end -> kill/archive). Note: OpenClaw >= mid-2026 requires gateway protocol 4; TS happy-cli hardcodes 3, so upstream TS is broken against current OpenClaw too (we match TS); `happy-rs openclaw|agy` |
| F8 | `agent-runtime`: message queue, permission engine, turn and thinking state, mode switching, special commands | `agent/core`, `MessageQueue2`, `loop.ts`, permission handlers | **Claude remote path done 2026-12-06**: queue, permission engine, common RPCs, remote launcher + runClaude lifecycle (`happy-claude`), `happy-rs` binary; e2e vs local happy-server with real Claude (prompt -> permission approved via app RPC -> file written -> envelopes -> killSession archive), 20 MB RSS. goal status + `goal-action` RPC + remote scanner done; release-build RSS after a real turn: 13.5 MB. Offline start done: server down -> claude runs locally, health check with TS backoff, session created + offline transcript synced on reconnect (e2e `offline_start`). |
| F9 | `transcript`: incremental tailer plus a scanner that follows several sessions | `sessionScanner.ts` | **done 2026-12-06**: bounded tailer + multi-session scanner (`happy-claude::scanner`: pending/current/watched sessions, 60s phantom drop, cross-file dedupe via 64-bit key hashes, RawJSONLines validation, goal events, notify + 3s tick) |
| F10 | `happy-daemon`: control API compatible with the TS daemon, spawn and supervision, state files, install, doctor | `daemon/*` | **done 2026-12-06**: full daemon (spawn/track via webhook, resume-in-place, sessions.json, heartbeat/self-restart, machine RPCs incl. fork/rewind/duplicate/stop-daemon, control API, doctor, systemd/launchd install), `happy-rs daemon ...`; control API byte-diffed vs TS controlServer (34 cases identical); TS controlClient drives the Rust daemon; e2e vs local server; can spawn TS `happy` sessions via HAPPY_DAEMON_SESSION_COMMAND |
| F11 | Local mode: attach the agent to the terminal, signal forwarding, hook server, tmux integration, a new way to detect "thinking" (the TS fetch-patch is broken with native claude) | `claudeLocal*`, launcher scripts | **core done 2026-12-06**: claude_local (terminal-attached, --session-id/--resume/--continue/-r/-c rules, signal stop), local launcher (scanner forwarding + local image upload, abort/switch RPCs, switch on app message), local<->remote loop with switch events + controlledByUser, thinking via Claude hooks (UserPromptSubmit/Stop) instead of TS fetch patching; tested vs local server with a fake terminal claude. remote-mode terminal view done (space×2 / Ctrl-T switch, Ctrl-C×2 exit, 15s confirm timeout; key logic unit-tested vs TS rules). Sandbox done: config builder identical to TS (5 cases), wrapping via the real `@anthropic-ai/sandbox-runtime` in a node shim (same bwrap/sandbox-exec + proxy as TS); needs socat on Linux, else warns and runs unsandboxed like TS. tmux live e2e passed (`daemon_tmux`: daemon spawns into an isolated tmux server, pane pid == session hostPid, stop-session kills it). Sandbox enforcement test written (`sandbox_enforces_fs_and_network`) but cannot run on dev host: `kernel.apparmor_restrict_unprivileged_userns=1` blocks bwrap for every caller (TS too) |

## Agent terminal displays
**done 2026-12-06**: `happy-tui` (messageBuffer + Codex/Gemini/Agy displays, ratatui) wired into the codex/gemini/agy runners at the TS call sites; real-PTY test (`tty_displays`) shows title/status bar, Ctrl-C confirm, second Ctrl-C exits, for all three.

## Auth CLI
**done 2026-12-06**: `happy-rs auth login [--force]|logout|status` (mobile QR rendered in terminal / web URL, V1+V2 responses), auto-login before a terminal session without credentials; e2e vs local server with simulated app approval.

## Build order
1. F3, the protocol
2. F2 finished, then F4, the client
3. F1 finished
4. F8, the runtime
5. F5 mappers, Claude first
6. F10, the daemon
7. F11, local mode
8. F6, Codex
9. ACP / Gemini
10. F7 OpenClaw, then Agy
11. TUI and the auth/login screens

Work one step at a time, with tests, and report after each.

## How each part is verified
- **Crypto:** test values produced by the TS `encryption.ts`, checked in both directions.
- **Socket.IO:** tests against the real Node `socket.io` 4.8.x server, plus a live check against the relay.
- **Mappers:** feed the same fixtures through TS and Rust and compare the output envelopes (ids normalized).
- **Agent SDK:** a fake-claude protocol test, plus a live run against the real `claude` binary.
- **End to end:** sessions visible and fully controllable from the mobile app (text, tools, permissions, abort, archive, file RPCs).
- **Soak test:** run agent workers on happy-rs alongside Node workers and compare memory and CPU over at least 24 hours.

## Done when
- Every happy-cli command and feature works through happy-rs, and the mobile app can't tell the difference.
- The daemon can run happy-rs sessions (behind a flag at first), then replace Node entirely.
- All production sessions on the dev host have migrated and memory targets hold.

## References
- `DESIGN.md`: architecture notes
- `docs/PROTOCOL.md`: the wire spec extracted from the TS code
- `docs/FRAMEWORKS.md`: the full build-versus-adopt inventory
- The TS memory fix (an interim mitigation) is on branch `fix/scanner-incremental-read` in `~/projects/happy`
