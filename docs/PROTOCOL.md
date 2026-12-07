# Happy per-session wire protocol (extracted from happy-cli TS, 2026-12-06)

Source refs are relative to `~/projects/happy/packages/happy-cli/src/`. [MVP] = needed for remote-only MVP.

## 1. Auth / disk [MVP]
- Home: `$HAPPY_HOME_DIR` (~ expanded) else `~/.happy`. Files: `access.key`, `settings.json`(+`.lock`),
  `daemon.state.json`(+`.lock`), `sessions.json`, `logs/`, `tmp/hooks/`. (`configuration.ts:37-50`)
- Server: `HAPPY_SERVER_URL` > settings `.serverUrl` > `https://api.cluster-fluster.com`.
- `access.key` (`persistence.ts:213-260`), std base64 w/ padding:
  - legacy: `{token, secret: b64 32B}`
  - dataKey: `{token, encryption: {publicKey: b64 32B (account Curve25519), machineKey: b64 32B}}`
- `settings.json`: needs `machineId` (exit if missing), optional `sandboxConfig`. Writes: O_EXCL lock (stale 10s) + tmp+rename.
- REST headers: `Authorization: Bearer <token>`, `Content-Type: application/json`, `X-Happy-Client: cli-coding-session/<ver>`
  (push-event uses `cli-daemon/<ver>`).

## 2. Encryption [MVP] (`api/encryption.ts`)
- Payload = `b64(encrypt(key, variant, utf8(JSON.stringify(v))))`.
- legacy: NaCl secretbox XSalsa20-Poly1305, `nonce[24] || ct+tag16`, key = `secret` (all sessions).
- dataKey: AES-256-GCM, `0x00 || nonce[12] || ct || tag[16]`, no AAD; reject version != 0 or len < 29.
  Key = random 32B per session.
- Session key wrap: ephemeral X25519 keypair + nonce24; `crypto_box(sessionKey, nonce, creds.publicKey, ephSecret)`;
  `dataEncryptionKey = b64(0x00 || ephPub32 || nonce24 || boxCt48)`. (NOT libsodium crypto_box_seal.)
- Encrypted: session metadata, agentState, message bodies, RPC params/results, machine metadata/daemonState (machineKey).
- [OPT] blob key: `deriveKey(sessionKey,'Happy Blobs',['session'])` (legacy: secret, ['master']);
  root `I=HMAC-SHA512(key=utf8(usage+' Master Seed'), seed)` key=I[..32] chain=I[32..];
  child `I=HMAC-SHA512(chain, 0x00||utf8(index))`. Blobs: secretbox `nonce24||ct`.

## 3. HTTP
- [MVP] `POST /v1/machines` `{id, metadata: b64enc(MachineMetadata), daemonState?, dataEncryptionKey?: b64(0x00||sealed(machineKey))}`.
  MachineMetadata `{host, platform, happyCliVersion, homeDir, happyHomeDir, happyLibDir, cliAvailability?, resumeSupport?}`.
  Errors (403/409/5xx/404/net) -> continue offline.
- [MVP] `POST /v1/sessions` (60s) `{tag: uuidv4, metadata: b64enc, agentState: b64enc|null, dataEncryptionKey: b64|null}`.
  Server upserts by (account, tag); stores tag/metadata/dataEncryptionKey only (agentState ignored -> null, v0).
  Resp `{session:{id, seq, metadata, metadataVersion, agentState, agentStateVersion, dataEncryptionKey, active, activeAt, createdAt, updatedAt, lastMessage}}`.
- Initial metadata keys: `path, host, version, os, machineId, homeDir, happyHomeDir, happyLibDir, happyToolsDir,
  startedFromDaemon, hostPid, startedBy('daemon'|'terminal'), lifecycleState:'running', lifecycleStateSince, flavor:'claude',
  sandbox, dangerouslySkipPermissions` [+ parentSessionId, forkedFromMessageId, isSideChat].
  Later: `claudeSessionId, tools, slashCommands, mcpServers[{name,status}], skills, summary{text,updatedAt}, archivedBy, archiveReason`.
  (`api/types.ts:282-334`)
- AgentState: `{controlledByUser, requests:{[id]:{tool, arguments, createdAt, toolUseId?}},
  completedRequests:{[id]:{...,completedAt, status:'canceled'|'denied'|'approved', reason?, mode?, decision?, allowTools?, toolUseId?}},
  usageLimits?, agentGoalStatus?}`.
- [MVP] Send: `POST /v3/sessions/:id/messages` `{messages:[{content: b64enc, localId: uuidv4}]}`, <=50/batch, newest 50 first
  then backfill; server dedupes localId; resp `{messages:[{id,seq,localId,createdAt,updatedAt}]}` -> lastSeq=max(seq).
  Retry forever, jitter 250ms-1s.
- [MVP] Fetch: `GET /v3/sessions/:id/messages?after_seq=N&limit=100` -> `{messages:[{id,seq,content:{t:'encrypted',c},localId,createdAt,updatedAt}], hasMore}`.
  On every socket connect. Reconnect-resume: just advance lastSeq.
- [MVP] Archive: `POST /v1/sessions/:id/archive` `{}` (3s).
- [OPT] `POST /v1/sessions/:id/push-event` `{kind:'done'|'permission'|'question', title, body, data:{...,kind,sessionTitle,url:'/session/<id>'}}`;
  titles "It's ready!" / "Permission request" / "Clarification needed"; body = summary.text or basename(path).
- [OPT] attachments: `.../attachments/request-download {ref}` -> `{downloadUrl}` (Bearer only if same server); `request-upload`.

## 4. Socket.IO v4 [MVP]
- URL serverUrl, path `/v1/updates`, websocket only, no built-in reconnect (CLI retries every 3s + once at 1s).
  Server ping 15s / timeout 45s.
- auth: `{token, clientType:'session-scoped', sessionId, happyClient:'cli-coding-session/<ver>'}`.
- Emit:
  - `session-alive` (volatile) `{sid, time, thinking, mode:'local'|'remote'}` every 2000ms + on change (dropped if time >10min old).
  - `update-metadata` `{sid, expectedVersion, metadata: b64enc}` ack `{result:'success'|'version-mismatch', version, metadata}|{result:'error'}`;
    on mismatch adopt server value, re-run updater, retry w/ backoff; serialized.
  - `update-state` `{sid, expectedVersion, agentState: b64enc|null}` same ack with `agentState`.
  - `rpc-register`/`rpc-unregister` `{method:"<sid>:<name>"}`; re-register ALL on every connect.
  - [OPT] `usage-report` `{key:'claude-session', sessionId, tokens:{total,input,output,cache_creation,cache_read}, cost:{total,input,output}}`.
  - `session-end` `{sid, time}`. `ping` w/ ack (flush). `message` exists but unused.
- Receive:
  - `rpc-request` `{method, params: b64enc}` + ack -> reply bare string b64(encrypt(result)). Unknown -> `{error:'Method not found'}`;
    throw -> `{error: msg}`; undefined result -> TS encrypts 0-byte plaintext (we send `null`; verify app).
  - `update` `{id, seq, body, createdAt}`:
    - `new-message` `{sid, message:{id, seq, localId, content:{t:'encrypted',c}, createdAt, updatedAt}}`: apply only if seq==lastSeq+1, else HTTP refetch.
    - `update-session` `{id, metadata?:{version,value}, agentState?:{version,value|null}}`: apply if newer;
      `metadata.lifecycleState` in {archiveRequested, archived} -> cleanup.
    - `update-machine` ignored. `ephemeral`, `auth`, `error`, `rpc-registered/...` ignored.

## 5. Message envelopes
- Inbound user: `{role:'user', content:{type:'text', text}, localKey?, meta?}`; meta: `sentFrom, permissionMode, model (null resets),
  fallbackModel, customSystemPrompt, appendSystemPrompt, allowedTools, disallowedTools, effort, displayText, modelProviderId`.
- [OPT] inbound file: `{role:'session', content:{type:'session', data:{id,time,role:'user',ev:{t:'file',ref,name,size,mimeType?,image?}}}}`.
- Outbound session protocol [MVP]: `{role:'session', content: SessionEnvelope, meta:{sentFrom:'cli'}}`
  SessionEnvelope `{id: cuid2, time, role:'user'|'agent', turn?: cuid2, subagent?: cuid2, claudeUuid?, usage?, ev}`; optional keys omitted (never null).
  ev: `text{text,thinking?}`, `service{text}`, `tool-call-start{call,name,title,description,args}`, `tool-call-end{call}`,
  `file{...}`, `turn-start`, `turn-end{status:'completed'|'failed'|'cancelled'}`, `start{title?}`, `stop`.
  subagent id = `'c' + sha256hex("claude-subagent:"+toolUseId)[0..23]`. (`happy-wire/src/sessionProtocol.ts:110-174`)
- Outbound legacy event [MVP]: `{role:'agent', content:{id: uuidv4, type:'event', data: ev}}` (no meta);
  ev `{type:'switch',mode}|{type:'message',message}|{type:'permission-mode-changed',mode}|{type:'ready'}`.
  Strings: 'Aborted by user', 'Context was reset', 'Compaction started', 'Compaction completed', launch failure text, 30s missing-transcript warning.
- Mapper (`claude/utils/sessionProtocolMapper.ts:497-709`, stateful turn + subagents):
  - summary/system/isCompactSummary -> none (summary updates metadata.summary).
  - assistant: ensure turn (turn-start); text->text, thinking->text{thinking:true}, tool_use->tool-call-start
    (title = input.description truncated to 77+'...' if >80, else "<name> call"; description=title). Task hidden;
    Task/Agent register subagent. claudeUuid=line uuid. usage on last eligible envelope.
  - user isMeta skip; string content: sidechain -> agent text; else close turn (stop subagents, turn-end completed) + user text.
  - user array w/o tool_result: close turn + user text per non-blank block. tool_result -> tool-call-end (+ subagent stop).
  - subagent buffering until parent tool_use seen; one-time `start{title}`.
- SDK->log (`sdkToLogConverter.ts`): wrap `{parentUuid,isSidechain,userType:'external',cwd,sessionId,version,gitBranch,uuid,timestamp,type,message,parent_tool_use_id?}`;
  `result` -> none but remember modelUsage.contextWindow -> usage.context_window; remote drops `system`;
  abort -> synthetic tool_result is_error "[Request interrupted by user for tool use]"; approved/denied results get `permissions{date,result,mode?,allowedTools?}`.
- Ordering: top-level assistant w/ tool_use held 250ms (released early by permission request / tool_result); otherwise FIFO.
- turn-end: completed on SDK `result`; cancelled on abort; failed on launch error.

## 6. RPCs (`"<sid>:<name>"`, encrypted)
- [MVP] `permission {id, approved, reason?, mode?, allowTools?, decision?, updatedInput?}` -> void.
- [MVP] `abort {reason?}` -> void. [MVP] `killSession {}` -> `{success:true, message:'Killing happy-cli process'}` then archive cleanup.
- [OPT] `switch {to}` (toggle; app expects bool), `bash {command,cwd?,timeout?=30000}` -> `{success,stdout?,stderr?,exitCode?,error?}`,
  `readFile {path}` -> `{success,content?:b64,error?}`, `writeFile {path,content,expectedHash?}` -> `{success,hash?,error?}`,
  `listDirectory`, `getDirectoryTree {path,maxDepth}`, `ripgrep`/`difftastic {args,cwd?}`, `goal-action {action,objective?}`.
  Path check: must be within session path, else `Access denied: Path '<p>' is outside the working directory`.
- Permission flow (`permissionHandler.ts`): id = toolUseID or `${agentID}:${toolUseID}`. Order: AskUserQuestion asks; allowlist
  (`Bash(cmd)`, `Bash(prefix:*)`, tool) allows; ExitPlanMode asks; bypass/yolo allows; acceptEdits allows Edit/MultiEdit/Write/NotebookEdit;
  plan allows non-dangerous; else ask. Ask = agentState.requests[id] + push + release held msg + await RPC.
  Allow -> `{behavior:'allow', updatedInput:{...input,...updatedInput}}`; deny -> `{behavior:'deny', message: reason || "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed."}`.
  Then move to completedRequests. reset(): pending -> canceled ('Previous CLI process exited before responding' at startup).
  meta.permissionMode mapping: yolo->bypassPermissions; safe-yolo/read-only->default; default ignored while in bypass/yolo.

## 7. Driving claude (remote) [MVP]
- Spawn `claude` (or existing HAPPY_CLAUDE_PATH), cwd=session path, stdio [pipe,pipe,ignore]:
  `--output-format stream-json --verbose --input-format stream-json [--effort e] [--model m] --permission-prompt-tool stdio
   [--resume id] [--allowedTools ...] [--disallowedTools ...] [--mcp-config json] [--permission-mode m] [--fallback-model m] --settings <hooks>`.
  allowedTools always has `mcp__happy__change_title`. Env: CLAUDE_CODE_ENTRYPOINT=remote_mobile (if unset), drop NODE_OPTIONS/DEBUG,
  set CLAUDE_AGENT_SDK_VERSION, add 127.0.0.1 to NO_PROXY.
- First stdin line: `{type:'control_request', request_id, request:{subtype:'initialize', hooks, systemPrompt?|appendSystemPrompt?}}`
  (preset claude_code + append Happy system prompt; customSystemPrompt -> systemPrompt=custom+"\n\n"+prompt).
- stdin user: `{"type":"user","message":{"role":"user","content":...},"parent_tool_use_id":null}` (images first, base64, mime by magic).
- control_request subtypes: interrupt, set_permission_mode{mode}, set_model. control_response success/error `{type:'control_response',response:{subtype,request_id,response|error}}`.
- stdout: system(init: session_id, tools, slash_commands, mcp_servers, skills), assistant, user, result, rate_limit_event,
  control_response, control_request{subtype:'can_use_tool', tool_name, input, tool_use_id, agent_id?, permission_suggestions},
  control_cancel_request, keep_alive.
- Loop: push first msg; on init -> metadata tools/etc, wait <=30s for transcript file, set metadata.claudeSessionId;
  on result -> thinking=false, turn-end completed, push 'done' if idle, await next msg; mode-hash change or isolated -> end stdin, respawn --resume.
- Mode hash: sha256(deterministic JSON {isPlan, model, fallbackModel, customSystemPrompt, appendSystemPrompt, allowedTools, disallowedTools, effort}).
  Same-hash queued messages joined by "\n". Defaults: permission yolo, model opus, effort medium.
- /clear (reset id, 'Context was reset'), /compact (isolated, isCompactSummary), /mcp, /skills (local synthetic reply).
- Abort: kill (or `interrupt`), synthetic interrupted tool results, turn-end cancelled, 'Aborted by user', reset permissions/overrides (keep model/effort).
  A denied tool also ends the process.
- [OPT] Happy MCP server (streamable HTTP, tool change_title), SessionStart hook forwarder, local mode (no PTY; fd3 fetch-start/end JSON lines), mode switching.

## 8. Daemon
- Spawn: `node <lib>/dist/index.mjs claude --happy-starting-mode remote --started-by daemon [--permission-mode] [--model] [--effort] [--resume id]`,
  detached, stdio ignore; env may include CLAUDE_CODE_OAUTH_TOKEN, HAPPY_FORKED_FROM_*, HAPPY_SIDE_CHAT, HAPPY_FORK_CLAUDE_SESSION_ID.
  Daemon waits 15s for the webhook.
- Report [MVP w/ daemon]: read `~/.happy/daemon.state.json` `{pid, httpPort, ...}`, check pid alive;
  `POST http://127.0.0.1:<httpPort>/session-started` `{sessionId, metadata (plaintext, incl hostPid), encryption:{encryptionKey: b64 raw key,
  encryptionVariant, seq, metadataVersion, agentStateVersion}}` -> `{status:'ok'}`; retry 100ms up to 3s. Done after create, before socket.
- Resume-in-place env: HAPPY_RECONNECT_SESSION_ID / _ENCRYPTION_KEY / _ENCRYPTION_VARIANT / _SEQ / _METADATA_VERSION / _AGENT_STATE_VERSION
  -> skip create, skip history replay, suppress next archive signal, set lifecycleState running.
- Stop: SIGTERM. Cleanup: SIGINT/SIGTERM -> session-end, archive, flush (10s), close. killSession/archive/crash -> first metadata
  lifecycleState:'archived', archivedBy:'cli', archiveReason:'User terminated', then same.
