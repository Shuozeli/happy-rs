//! Shared golden harness: runs a case (the JSON format of `tests/golden/gen.mts`) through the Rust
//! port, normalizes nondeterministic fields and compares with the TypeScript results.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use agent_runtime::queue::Attachment;
use happy_codex::mapper::{map_codex_message_to_session_envelopes, map_codex_processor_message_to_session_envelopes, map_codex_thread_to_session_envelopes, CodexTurnState};
use happy_codex::pipeline::{CodexEventPipeline, Output};
use happy_codex::protocol::{classify_line, ClientCore, Line, PendingTurn, PreparedApproval};
use happy_codex::reasoning::ProcessorMessage;
use happy_codex::types::ReviewDecision;
use happy_protocol::session::{create_envelope, EnvelopeOptions, SessionEvent, SessionRole};
use happy_protocol::state::PermissionMode;
use serde_json::{json, Map, Value};

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect()).unwrap_or_default()
}

fn init_state(init: Option<&Value>) -> CodexTurnState {
    let mut s = CodexTurnState::default();
    let Some(init) = init else { return s };
    s.current_turn_id = init.get("currentTurnId").and_then(Value::as_str).map(str::to_owned);
    s.started_subagents.extend(strings(init.get("startedSubagents")));
    s.active_subagents.extend(strings(init.get("activeSubagents")));
    for (k, v) in [("providerSubagentToSessionSubagent", &mut s.provider_subagent_to_session_subagent), ("subagentTitles", &mut s.subagent_titles)] {
        for p in init.get(k).and_then(Value::as_array).into_iter().flatten() {
            v.insert(p[0].as_str().unwrap().into(), p[1].as_str().unwrap().into());
        }
    }
    s
}

fn envs(e: Vec<happy_protocol::session::SessionEnvelope>) -> Value {
    serde_json::to_value(e).unwrap()
}

fn output_json(o: Output) -> Value {
    match o {
        Output::Envelope(e) => json!({ "envelope": e }),
        Output::Message(m) => json!({ "message": m }),
        Output::Thinking(t) => json!({ "thinking": t }),
        Output::Goal(g) => json!({ "goal": g }),
    }
}

fn processor_message(v: &Value) -> ProcessorMessage {
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
    match v["type"].as_str().unwrap() {
        "reasoning" => ProcessorMessage::Reasoning { message: s("message") },
        "tool-call" => ProcessorMessage::ToolCall { call_id: s("callId"), name: s("name"), input: v["input"].as_object().cloned().unwrap_or_default() },
        _ => ProcessorMessage::ToolResult { call_id: s("callId"), content: v["output"]["content"].as_str().map(str::to_owned), status: v["output"]["status"].as_str().map(str::to_owned) },
    }
}

fn run_live(case: &Value) -> Vec<Value> {
    let mut p = CodexEventPipeline::new();
    p.state = init_state(case.get("init"));
    case["ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| {
            let out = match op["op"].as_str().unwrap() {
                "event" => p.handle_event(&op["msg"]),
                "finishTurn" => p.finish_turn(),
                "clear" => p.clear(),
                "abort" => p.abort_reasoning(),
                o => panic!("unknown op {o}"),
            };
            json!({ "outputs": out.into_iter().map(output_json).collect::<Vec<_>>() })
        })
        .collect()
}

fn run_stream(case: &Value) -> Vec<Value> {
    let mut core = ClientCore { thread_id: case["threadId"].as_str().map(str::to_owned), ..Default::default() };
    let mut p = CodexEventPipeline::new();
    case["ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| {
            let (events, outputs) = match op["op"].as_str().unwrap() {
                "line" => {
                    let events = match classify_line(&op["msg"].to_string()) {
                        Some(Line::Notification { method, params }) => core.handle_notification(&method, &params),
                        _ => vec![],
                    };
                    let outputs: Vec<Output> = events.iter().flat_map(|e| p.handle_event(e)).collect();
                    (events, outputs)
                }
                "beginTurn" => {
                    core.pending_turn = Some(PendingTurn { tx: None, turn_id: None });
                    (vec![], vec![])
                }
                "finishTurn" => (vec![], p.finish_turn()),
                "clear" => (vec![], p.clear()),
                "abort" => (vec![], p.abort_reasoning()),
                o => panic!("unknown op {o}"),
            };
            json!({ "events": events, "outputs": outputs.into_iter().map(output_json).collect::<Vec<_>>() })
        })
        .collect()
}

fn run_mapper(case: &Value) -> Vec<Value> {
    let mut st = init_state(case.get("init"));
    case["ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| {
            if op["op"] == "processor" {
                let e = map_codex_processor_message_to_session_envelopes(&processor_message(&op["msg"]), op["currentTurnId"].as_str());
                return json!({ "envelopes": envs(e) });
            }
            let e = map_codex_message_to_session_envelopes(&op["msg"], &mut st);
            json!({ "currentTurnId": st.current_turn_id, "envelopes": envs(e) })
        })
        .collect()
}

pub fn image_dir() -> PathBuf {
    std::env::temp_dir().join(format!("happy-codex-golden-images-{}", std::process::id()))
}

fn subst_images(v: &Value) -> Value {
    serde_json::from_str(&v.to_string().replace("$IMGDIR", &image_dir().display().to_string())).unwrap()
}

async fn run_thread(case: &Value) -> Vec<Value> {
    if case["kind"] == "thread" {
        return vec![json!({ "envelopes": envs(map_codex_thread_to_session_envelopes(&case["thread"])) })];
    }
    let dir = image_dir();
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in case["files"].as_object().into_iter().flatten() {
        let b: Vec<u8> = bytes.as_array().unwrap().iter().map(|x| x.as_u64().unwrap() as u8).collect();
        std::fs::write(dir.join(name), b).unwrap();
    }
    let e = happy_codex::backfill::build_codex_thread_backfill_envelopes(&subst_images(&case["thread"]), |a: Attachment, o: EnvelopeOptions| async move {
        if a.name.contains("fail") {
            return Err("upload failed".to_string());
        }
        create_envelope(SessionRole::User, SessionEvent::File { reference: format!("ref-{}-{}", a.name, a.data.len()), name: a.name.clone(), size: a.data.len() as u64, mime_type: Some(a.mime_type.clone()), image: None }, o).map_err(|e| e.0)
    })
    .await;
    vec![json!({ "envelopes": envs(e) })]
}

fn decision(v: &Value) -> ReviewDecision {
    if let Some(cmd) = v.pointer("/approved_execpolicy_amendment/proposed_execpolicy_amendment").and_then(Value::as_array) {
        return ReviewDecision::ApprovedExecpolicyAmendment(cmd.iter().map(|c| c.as_str().unwrap().to_owned()).collect());
    }
    ReviewDecision::parse(v).unwrap_or(ReviewDecision::Denied)
}

fn run_client(case: &Value) -> Vec<Value> {
    let mut core = ClientCore::default();
    let mut decisions: VecDeque<Value> = case.get("decisions").and_then(Value::as_array).cloned().unwrap_or_default().into();
    let mut holds: VecDeque<(Value, PreparedApproval)> = VecDeque::new();
    let mut rxs: Vec<tokio::sync::oneshot::Receiver<bool>> = Vec::new();
    let mut out = Vec::new();
    for op in case["ops"].as_array().unwrap() {
        let (mut events, mut approvals, mut responses) = (Vec::new(), Vec::new(), Vec::new());
        let respond = |id: &Value, result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
        match op["op"].as_str().unwrap() {
            "setThread" => core.thread_id = op["id"].as_str().map(str::to_owned),
            "beginTurn" => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                core.pending_turn = Some(PendingTurn { tx: Some(tx), turn_id: op.get("turnId").and_then(Value::as_str).map(str::to_owned) });
                rxs.push(rx);
            }
            "clearThreadState" => core.clear_thread_state(),
            "release" => {
                let (id, prepared) = holds.pop_front().unwrap();
                let r = core.finish_approval(&prepared, &decision(&op["decision"]));
                responses.push(respond(&id, r));
            }
            "line" => {
                let raw = match op.get("raw").and_then(Value::as_str) {
                    Some(r) => r.to_owned(),
                    None => op["msg"].to_string(),
                };
                match classify_line(&raw) {
                    Some(Line::Notification { method, params }) => events = core.handle_notification(&method, &params),
                    Some(Line::ServerRequest { id, method, params }) => match core.prepare_server_request(&id, &method, &params) {
                        None => responses.push(respond(&id, json!({}))),
                        Some(p) => {
                            approvals.push(p.request.to_json());
                            let d = decisions.pop_front().unwrap_or(json!("approved"));
                            if d == "hold" {
                                holds.push_back((id, p));
                            } else {
                                let r = core.finish_approval(&p, &decision(&d));
                                responses.push(respond(&id, r));
                            }
                        }
                    },
                    _ => {}
                }
            }
            o => panic!("unknown op {o}"),
        }
        happy_codex::protocol::deliver(core.take_resolutions());
        let mut resolved = Vec::new();
        for rx in rxs.iter_mut() {
            if let Ok(v) = rx.try_recv() {
                resolved.push(json!(v));
            }
        }
        let protocol = match core.notification_protocol {
            happy_codex::protocol::NotificationProtocol::Unknown => "unknown",
            happy_codex::protocol::NotificationProtocol::Legacy => "legacy",
            happy_codex::protocol::NotificationProtocol::Raw => "raw",
        };
        out.push(json!({ "events": events, "approvals": approvals, "responses": responses, "resolved": resolved, "threadId": core.thread_id, "turnId": core.turn_id, "protocol": protocol }));
    }
    out
}

fn mode(v: &Value) -> PermissionMode {
    PermissionMode::parse(v.as_str().unwrap()).unwrap()
}

fn run_unit(case: &Value) -> Vec<Value> {
    use happy_codex::goal::*;
    use happy_codex::*;
    case["ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| {
            let a = op["args"].as_array().unwrap();
            let s = |i: usize| a[i].as_str().unwrap_or_default().to_owned();
            let goal_cmd = |c: Option<CodexGoalCommand>| match c {
                None => Value::Null,
                Some(CodexGoalCommand::Clear) => json!({ "type": "clear" }),
                Some(CodexGoalCommand::Set(o)) => json!({ "type": "set", "objective": o }),
            };
            let r: Result<Value, String> = match op["fn"].as_str().unwrap() {
                "parseCodexGoalCommand" => Ok(goal_cmd(parse_codex_goal_command(&s(0)))),
                "parseCodexGoalActionParams" => Ok(goal_cmd(parse_codex_goal_action_params(&a[0]))),
                "mapCodexGoalEventToAgentGoalStatus" => {
                    let caps = codex_goal_action_capabilities(a[2].as_bool().unwrap_or(false));
                    Ok(serde_json::to_value(map_codex_goal_event_to_agent_goal_status(&a[0], a[1].as_str(), caps)).unwrap())
                }
                "buildCodexTurnPrompt" => Ok(json!(prompt::build_codex_turn_prompt(&s(0), a[1].as_str(), a[2].as_bool().unwrap(), a[3].as_bool().unwrap()))),
                "stripHappySystemBlocks" => Ok(json!(prompt::strip_happy_system_blocks(&s(0)))),
                "hashCodexEnhancedMode" => {
                    let m = &a[0];
                    Ok(json!(prompt::hash_codex_enhanced_mode(&prompt::CodexEnhancedMode {
                        permission_mode: mode(&m["permissionMode"]),
                        model: m["model"].as_str().map(str::to_owned),
                        append_system_prompt: m["appendSystemPrompt"].as_str().map(str::to_owned),
                        effort: m["effort"].as_str().and_then(types::ReasoningEffort::parse),
                    })))
                }
                "resolveCodexExecutionPolicy" => {
                    let (ap, sb) = policy::resolve_codex_execution_policy(mode(&a[0]), a[1].as_bool().unwrap());
                    Ok(json!({ "approvalPolicy": ap.as_str(), "sandbox": sb.as_str() }))
                }
                "shouldAutoApproveCodexApproval" => Ok(json!(policy::should_auto_approve_codex_approval(mode(&a[0]), a[1].as_bool().unwrap()))),
                "extractCodexResumeFlag" => {
                    let args: Vec<String> = a[0].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_owned()).collect();
                    cli::extract_codex_resume_flag(&args).map(|(id, rest)| json!({ "resumeThreadId": id, "args": rest }))
                }
                "listCodexRewindPoints" => Ok(json!(fork::list_codex_rewind_points(&a[0]))),
                "isCodexClearText" => Ok(json!(prompt::is_codex_clear_text(&s(0)))),
                "detectSupportedImageType" => {
                    let b: Vec<u8> = a[0].as_array().unwrap().iter().map(|x| x.as_u64().unwrap() as u8).collect();
                    Ok(images::detect_supported_image_type(&b).map(|t| json!({ "mimeType": t.mime_type, "extension": t.extension })).unwrap_or(Value::Null))
                }
                "resolveCodexImageCacheDir" => Ok(json!(images::resolve_codex_image_cache_dir(Path::new("/unused"), &s(0), Some(Path::new(&s(1)))).display().to_string())),
                "localeSort" => {
                    let mut v: Vec<String> = a[0].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_owned()).collect();
                    v.sort_by(|x, y| skills::locale_compare(x, y));
                    Ok(json!(v))
                }
                f => panic!("unknown fn {f}"),
            };
            match r {
                Ok(v) => json!({ "result": v }),
                Err(e) => json!({ "error": e }),
            }
        })
        .collect()
}

/// Run one case through the Rust port, producing results in the TS JSON shape.
pub async fn run_case(case: &Value) -> Vec<Value> {
    match case["kind"].as_str().unwrap() {
        "live" => run_live(case),
        "stream" => run_stream(case),
        "mapper" => run_mapper(case),
        "thread" | "backfill" => run_thread(case).await,
        "client" => run_client(case),
        "unit" => run_unit(case),
        k => panic!("unknown kind {k}"),
    }
}

/// Maps random values to stable placeholders in order of first appearance.
#[derive(Default)]
struct Renamer(HashMap<String, String>);

impl Renamer {
    fn rename(&mut self, prefix: &str, v: &mut Value, keep: &HashSet<String>) {
        if let Value::String(s) = v {
            if keep.contains(s.as_str()) {
                return;
            }
            let n = self.0.len();
            *s = self.0.entry(s.clone()).or_insert_with(|| format!("<{prefix}{n}>")).clone();
        }
    }
}

fn collect_strings(v: &Value, out: &mut HashSet<String>) {
    match v {
        Value::String(s) => {
            out.insert(s.clone());
        }
        Value::Array(a) => a.iter().for_each(|v| collect_strings(v, out)),
        Value::Object(m) => m.values().for_each(|v| collect_strings(v, out)),
        _ => {}
    }
}

fn normalize(case: &Value, results: &mut [Value]) {
    let mut inputs = HashSet::new();
    let mut input_case = case.clone();
    if let Some(m) = input_case.as_object_mut() {
        m.remove("results");
    }
    collect_strings(&input_case, &mut inputs);
    inputs.retain(|s| !s.is_empty());
    let deterministic = matches!(case["kind"].as_str(), Some("thread" | "backfill"));
    let exact_time = deterministic && case["fuzzyTime"] != true;
    let mut turns = Renamer::default();
    let mut calls = Renamer::default();
    let mut ids = Renamer::default();
    let mut fix_env = |e: &mut Value, turns: &mut Renamer, calls: &mut Renamer| {
        if !deterministic {
            e["id"] = json!("<id>");
        } else if !e["id"].as_str().is_some_and(|i| i.contains(':')) {
            ids.rename("id", &mut e["id"], &inputs);
        }
        if !exact_time {
            e["time"] = json!(0);
        }
        if let Some(t) = e.get_mut("turn") {
            turns.rename("turn", t, &inputs);
        }
        if let Some(c) = e.get_mut("ev").and_then(|ev| ev.get_mut("call")) {
            calls.rename("call", c, &inputs);
        }
    };
    for r in results.iter_mut() {
        if r.get("error").is_some() {
            *r = json!({ "error": true });
            continue;
        }
        if let Some(t) = r.get_mut("currentTurnId") {
            turns.rename("turn", t, &inputs);
        }
        for e in r.get_mut("envelopes").and_then(Value::as_array_mut).into_iter().flatten() {
            fix_env(e, &mut turns, &mut calls);
        }
        for o in r.get_mut("outputs").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(e) = o.get_mut("envelope") {
                fix_env(e, &mut turns, &mut calls);
            }
        }
        if let Some(Value::Object(res)) = r.get_mut("result") {
            if res.contains_key("observedAt") {
                res.insert("observedAt".into(), json!(0));
            }
        }
    }
}

/// Deep equality with JS number semantics (1 == 1.0); object key order is not compared.
pub fn js_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_u64(), y.as_u64()) {
            (Some(x), Some(y)) => x == y,
            _ => x.as_f64() == y.as_f64(),
        },
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| js_eq(x, y)),
        (Value::Object(x), Value::Object(y)) => obj_eq(x, y),
        _ => a == b,
    }
}

fn obj_eq(x: &Map<String, Value>, y: &Map<String, Value>) -> bool {
    x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| js_eq(v, w)))
}

/// Compare TS vs Rust results of one case; returns the number of compared outputs.
pub async fn compare_case(case: &Value, ts: &[Value]) -> Result<usize, String> {
    let mut ts = ts.to_vec();
    let mut rs = run_case(case).await;
    normalize(case, &mut ts);
    normalize(case, &mut rs);
    if ts.len() != rs.len() {
        return Err(format!("result count {} (ts) vs {} (rust)", ts.len(), rs.len()));
    }
    let mut n = 0;
    for (i, (t, r)) in ts.iter().zip(&rs).enumerate() {
        if !js_eq(t, r) {
            let snip = |v: &Value| v.to_string().chars().take(2500).collect::<String>();
            return Err(format!("op #{i} differs\n  ts:   {}\n  rust: {}", snip(t), snip(r)));
        }
        n += ["envelopes", "outputs", "events", "approvals", "responses"].iter().map(|k| t.get(*k).and_then(Value::as_array).map_or(0, Vec::len)).sum::<usize>().max(1);
    }
    Ok(n)
}

pub fn happy_root() -> PathBuf {
    std::env::var_os("HAPPY_ROOT").map(PathBuf::from).unwrap_or_else(|| home().join("projects/happy"))
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// Run `gen.mts run` on `cases` with the real TypeScript sources; `None` if tsx is unavailable.
pub fn run_ts(cases: &[Value]) -> Option<Vec<Vec<Value>>> {
    let tsx = happy_root().join("node_modules/.bin/tsx");
    let tsconfig = happy_root().join("packages/happy-cli/tsconfig.json");
    if !tsx.exists() || !tsconfig.exists() {
        return None;
    }
    let mut path = std::env::var("PATH").unwrap_or_default();
    let nvm = home().join(".nvm/versions/node/v24.12.0/bin");
    if nvm.exists() {
        path = format!("{}:{path}", nvm.display());
    }
    let tmp = tempfile::tempdir().unwrap();
    let (cases_path, out_path) = (tmp.path().join("cases.json"), tmp.path().join("out.json"));
    std::fs::write(&cases_path, serde_json::to_vec(cases).unwrap()).unwrap();
    let gen = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/gen.mts");
    let status = std::process::Command::new(&tsx)
        .arg(&gen)
        .arg("run")
        .arg(&cases_path)
        .arg(&out_path)
        .env("PATH", path)
        .env("HAPPY_ROOT", happy_root())
        .env("TSX_TSCONFIG_PATH", tsconfig)
        .env("HAPPY_HOME_DIR", tmp.path().join("happy-home"))
        .env("CODEX_GOLDEN_IMAGES", image_dir())
        .status()
        .expect("spawn tsx");
    assert!(status.success(), "tsx gen.mts run failed");
    Some(serde_json::from_slice(&std::fs::read(&out_path).unwrap()).unwrap())
}
