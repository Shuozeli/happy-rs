# Framework inventory: what happy-rs needs to reach full parity

Goal: replace happy-cli **end to end** (every feature, not a remote-only MVP).
Source of truth: `~/projects/happy/packages/happy-cli` (about 38k lines of TS in `src/`, plus `packages/happy-wire`).

Each subsystem gets one verdict:
- **BUILD**: we write and own a complete framework crate, because nothing in Rust matches the protocol or the existing crates are thin.
- **ADOPT**: a mature Rust crate already exists. Writing our own would add risk without adding features. This covers TLS, crypto primitives, the async runtime and the like.
- **DECIDE**: both options are reasonable. Needs your call.

## 1. Protocol frameworks we BUILD (full feature, reusable, independent of Happy)

| # | Framework crate | Replaces (TS) | Full-feature scope | Status |
|---|---|---|---|---|
| F1 | `claude-agent` (Rust Claude Agent SDK) | `@anthropic-ai/claude-agent-sdk` 0.3.x, `src/claude/sdk/*` | <ul><li>Every outbound control subtype (37 in sdk.mjs: interrupt, set_permission_mode, set_model, set_max_thinking_tokens, mcp_status/toggle/reconnect/set_servers, rewind_files, get_context_usage, reload_plugins/skills, stop_task, background_tasks, get_settings, apply_flag_settings, …)</li><li>Inbound handling: can_use_tool, hook_callback, mcp_message, elicitation, cancel</li><li>**Typed** SDK messages: system/init, assistant, user, result, stream_event, rate_limit_event, task/post_turn summaries, …</li><li>Hooks registry</li><li>**In-process SDK MCP servers**</li><li>Every `Options` field: agents, plugins, sandbox, settingSources, jsonSchema, forkSession, resumeSessionAt, includePartialMessages, maxTurns/budget, …</li><li>`pending_permission_requests`</li><li>Streaming input</li><li>Abort semantics</li><li>Locating the claude executable</li></ul> | core protocol done + live-verified; typed layer, hooks, SDK MCP and all subtypes still to do |
| F2 | `socketio` (rename from `socketio-lite`) | `socket.io-client` 4.8 | <ul><li>Engine.IO 4: polling transport, websocket, and upgrade from polling to websocket</li><li>Socket.IO 5: binary attachments, multiple namespaces over one Manager</li><li>**Reconnection** with backoff, jitter and attempt limits</li><li>Connection-state recovery (pid/offset)</li><li>Volatile emits, buffering while offline, ack timeouts, `timeout().emitWithAck`</li><li>Ping watchdog, maxPayload, extra headers, proxy support</li></ul> | websocket + JSON + acks done; live vs relay OK |
| F3 | `happy-protocol` | `packages/happy-wire`, `src/api/types.ts`, `src/api/encryption.ts`, `utils/deriveKey.ts` | <ul><li>Typed wire schemas: session envelopes, legacy events, message meta, update bodies, RPC param/result types, metadata, agentState, machine</li><li>Both encryption variants, the key wrap, blob key derivation</li><li>cuid2 ids</li><li>Deterministic JSON plus the mode hash</li></ul> | not started |
| F4 | `happy-client` | `src/api/api.ts`, `apiSession.ts`, `apiMachine.ts`, `auth.ts`, `webAuth.ts`, `rpc/*`, `pushNotifications.ts` | <ul><li>REST: auth challenge, QR/web auth, machines, sessions, v3 messages, archive, attachments up/down, push-event</li><li>Session-scoped and machine-scoped sockets</li><li>CAS (compare-and-set) loops for metadata, agentState and daemonState</li><li>RPC registry with re-registration on reconnect</li><li>Outbox with localId dedup and backfill</li><li>Seq tracking plus HTTP catch-up</li><li>Offline mode + reconnection stub</li></ul> | not started |
| F5 | `session-mappers` | `claude/utils/sessionProtocolMapper.ts`, `sdkToLogConverter.ts`, `codex/utils/sessionProtocolMapper.ts`, `agent/adapters/*`, `acp/sessionUpdateHandlers.ts` | Agent event to Happy session-envelope mappers for **Claude, Codex, ACP (Gemini, …), Agy, OpenClaw**, with golden tests diffed against the TS output | not started |
| F6 | `codex-app-server` | `codex/codexAppServerClient.ts` + types | Client for the `codex app-server` stdio JSON-RPC 2.0 protocol: threads, turns, approvals, fork, resume, skills, goal status, image input | not started (DECIDE: we could depend on `codex-app-server-protocol` from openai/codex) |
| F7 | `openclaw` | `openclaw/*` (custom websocket protocol + auth) | Full client | not started |
| F8 | `agent-runtime` | `agent/core/*`, `agent/transport/*`, `utils/MessageQueue2.ts`, `BasePermissionHandler.ts`, `BaseReasoningProcessor.ts`, `claude/loop.ts` | The engine shared by all agents: message queue with mode-hash batching, permission engine (modes, allowlists, plan/acceptEdits rules, agentState requests), turn and thinking state, local/remote mode switching, launcher loop, special commands (/clear, /compact, /mcp, /skills, /goal) | not started |
| F9 | `transcript` | `claude/utils/sessionScanner.ts` | Incremental tail, dedupe, multi-session follow, dead-session handling | tailer done; the multi-session scanner on top is still to do |
| F10 | `happy-daemon` | `src/daemon/*` (fastify control server, spawn and supervision, `daemon.state.json`, `sessions.json`, install/uninstall, launchd/systemd, doctor) | Full daemon with a control HTTP API compatible with the TS daemon, so the two can be swapped either way | not started |
| F11 | Local (terminal) mode | `claudeLocal*.ts`, `scripts/claude_local_launcher.cjs`, hook server, `utils/tmux.ts`, `terminalStdinCleanup.ts` | <ul><li>Run agents attached to the terminal, plus a signal trampoline</li><li>SessionStart hook server</li><li>Thinking detection (see note)</li><li>Switching between local and remote with a keypress</li><li>tmux integration</li></ul> | not started |

**Note on F11 thinking detection:** the TS local launcher patches `global.fetch` inside claude's JS to stream fetch-start/fetch-end events on fd 3. **That no longer works with native claude (>= 2.1.113)**: our machines run `~/.local/share/claude/versions/2.1.319`, a native binary, so local-mode "thinking" is already broken in TS. A full Rust implementation needs another signal. Options are an `ANTHROPIC_BASE_URL` pass-through proxy, hook events (`--include-hook-events`), or watching the transcript. The TS file `modules/proxy/startHTTPDirectProxy.ts` already exists but nothing calls it.

## 2. Infrastructure we ADOPT (mature crates; recommendation)

| Need | TS today | Rust |
|---|---|---|
| async runtime, processes, timers | node | `tokio` |
| HTTP client | axios | `reqwest` (rustls) |
| HTTP server (daemon control, hook server, Happy MCP over HTTP) | fastify, http | `axum` / `hyper` |
| WebSocket | ws | `tokio-tungstenite` |
| TLS | node | `rustls` + `ring` |
| Crypto primitives | tweetnacl, @noble/ed25519, @noble/hashes, WebCrypto AES-GCM | RustCrypto: `crypto_secretbox`, `crypto_box`, `aes-gcm`, `ed25519-dalek`, `sha2`, `hmac` |
| JSON + schema validation | zod | `serde` (typed structs = the schema) |
| CLI parsing | hand-rolled | `clap` |
| Terminal UI | ink + react | `ratatui` + `crossterm` |
| QR code in terminal | qrcode-terminal | `qrcode` |
| Interactive prompts | inquirer | `inquire` |
| File watching | fs.watch | `notify` |
| Process list (doctor) | ps-list | `sysinfo` |
| Open browser | open | `open` |
| Temp files | tmp | `tempfile` |
| Logging | custom logger | `tracing` + file appender |

## 3. Build vs adopt: decided 2026-12-06, adopt `rmcp` (MCP) and `agent-client-protocol` (ACP)

| Need | TS today | Rust option to adopt | Build-our-own case |
|---|---|---|---|
| MCP (Happy MCP server for `change_title`, and the stdio bridge for codex) | `@modelcontextprotocol/sdk` 1.29 | `rmcp`, the official modelcontextprotocol/rust-sdk: server and client, stdio and streamable HTTP | F1's in-process SDK MCP servers need tight integration. rmcp can still sit underneath. |
| ACP (Gemini and other ACP agents) | `@agentclientprotocol/sdk` 0.14 | `agent-client-protocol`, the official Rust crate (Zed) | Little reason to build: the spec owner ships this crate |
| Sandbox | `@anthropic-ai/sandbox-runtime` 0.0.37 | Shell out to `bwrap` (Linux) or `sandbox-exec` (macOS), the same tools the TS runtime wraps | Building a full port of sandbox-runtime is a separate project |
| Expo push | expo-server-sdk | A few lines over reqwest | n/a (trivial) |
| ripgrep / difftastic RPCs | bundled binaries + tar unpack | Keep bundled binaries, or link the `grep` crates | Linking gives a single binary |

## 4. Scope boundary (confirmed 2026-12-06)

- **In:** everything in `packages/happy-cli`. That covers the agents (claude, codex, gemini/ACP, agy, openclaw), daemon, local and remote modes, auth/QR, the TUI, the sandbox command, resume, connect, doctor, and the file/shell RPCs.
- **Out unless you say otherwise:** `happy-server` (we use the hosted relay) and `happy-app` (mobile). Our crates speak their protocols byte-compatibly.

## 5. Proposed build order

1. F3 `happy-protocol`
2. F4 `happy-client`, which needs F2 `socketio` to be complete first
3. F1 `claude-agent` completed
4. F8 `agent-runtime`
5. F5 mappers (Claude first)
6. F10 daemon
7. F11 local mode
8. F6 codex
9. ACP / Gemini
10. F7 OpenClaw, Agy
11. TUI and auth UX

Each step has its own conformance tests: TS cross-vectors, a real Node socket.io server, golden-diffed mappers, and a live relay check.
