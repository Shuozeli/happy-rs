//! Golden tests against outputs recorded from the real happy-cli TypeScript code and the real
//! `@agentclientprotocol/sdk` zod schemas (`tests/fixtures/golden.json`, regenerated with
//! `cd ~/projects/happy/packages/happy-cli && tsx <crate>/tests/golden/gen.mts <crate>/tests/fixtures/golden.json`).
//! Random ids (UUIDs, cuid2) are normalized by order of first appearance; times are faked on the
//! TS side and injected on the Rust side.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use happy_acp::adapters::{MessageAdapter, MobileAgentType};
use happy_acp::backend::{
    AcpBackend, AcpBackendOptions, AcpPermissionHandler, McpServerSpec, PermissionDecision,
};
use happy_acp::config_metadata::*;
use happy_acp::gemini::utils::{
    format_options_xml, has_incomplete_options, parse_options_from_text, ConversationHistory,
    DiffProcessor, IdGen, ReasoningProcessor,
};
use happy_acp::handlers::{self, HandlerCtx, ToolTracking};
use happy_acp::jsonrpc::{AcpError, BoxFuture};
use happy_acp::message::{AgentMessage, McpServerConfig};
use happy_acp::permission::{Flavor, PermissionHandler, PermissionResponse};
use happy_acp::schema;
use happy_acp::session_manager::{AcpSessionManager, Env};
use happy_acp::transport::{
    DefaultTransport, GeminiTransport, StderrContext, ToolNameContext, TransportHandler,
};
use happy_protocol::session::TurnEndStatus;
use happy_protocol::state::{AgentState, Metadata, PermissionMode};
use serde_json::{json, Map, Value};

fn golden() -> &'static Value {
    static G: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    G.get_or_init(|| serde_json::from_str(include_str!("fixtures/golden.json")).unwrap())
}

/// Replace UUID-shaped strings (and, for envelope fields, any id) by first-appearance placeholders.
#[derive(Default)]
struct Norm {
    ids: HashMap<String, String>,
}

fn is_uuid(s: &str) -> bool {
    let p: Vec<&str> = s.split('-').collect();
    p.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&p)
            .all(|(n, x)| x.len() == *n && x.chars().all(|c| c.is_ascii_hexdigit()))
}

impl Norm {
    fn id(&mut self, s: &str) -> String {
        let n = self.ids.len();
        self.ids
            .entry(s.to_owned())
            .or_insert_with(|| format!("<id{n}>"))
            .clone()
    }
    fn uuids(&mut self, v: &Value) -> Value {
        match v {
            Value::String(s) if is_uuid(s) => Value::String(self.id(s)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.uuids(x)).collect()),
            Value::Object(o) => {
                Value::Object(o.iter().map(|(k, x)| (k.clone(), self.uuids(x))).collect())
            }
            other => other.clone(),
        }
    }
}

fn diff(label: &str, ts: &Value, rs: &Value, failures: &mut Vec<String>) {
    if ts != rs {
        failures.push(format!("{label}\n   ts: {ts}\n   rs: {rs}"));
    }
}

fn finish(name: &str, count: usize, failures: Vec<String>) {
    eprintln!(
        "golden {name}: {count} comparisons, {} failures",
        failures.len()
    );
    assert!(
        failures.is_empty(),
        "{name}: {} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ---------------------------------------------------------------- schema

#[test]
fn schema_matches_zod() {
    let mut f = Vec::new();
    let cases = golden()["schema"].as_array().unwrap();
    for (i, c) in cases.iter().enumerate() {
        let r = schema::parse(c["def"].as_str().unwrap(), &c["input"]);
        let label = format!("schema[{i}] {} {}", c["def"], c["input"]);
        match (c["ok"].as_bool().unwrap(), r) {
            (true, Ok(v)) => diff(&label, &c["value"], &v, &mut f),
            (false, Err(_)) => {}
            (ts, rs) => f.push(format!("{label}: ts ok={ts} rs={rs:?}")),
        }
    }
    assert!(cases.len() >= 40);
    finish("schema", cases.len(), f);
}

// ---------------------------------------------------------------- handlers

struct FakeCtx {
    transport: Box<dyn TransportHandler>,
    tools: ToolTracking,
    count: u64,
    emitted: Vec<Value>,
    idle: Option<u64>,
    tool_timers: BTreeMap<String, u64>,
}

impl HandlerCtx for FakeCtx {
    fn transport(&self) -> &dyn TransportHandler {
        self.transport.as_ref()
    }
    fn tools(&mut self) -> &mut ToolTracking {
        &mut self.tools
    }
    fn tool_call_count_since_prompt(&self) -> u64 {
        self.count
    }
    fn emit(&mut self, msg: AgentMessage) {
        self.emitted.push(msg.to_value());
    }
    fn emit_idle_status(&mut self) {
        self.emitted
            .push(json!({"type": "status", "status": "idle"}));
    }
    fn clear_idle_timeout(&mut self) {
        self.idle = None;
    }
    fn set_idle_timeout(&mut self, ms: u64) {
        self.idle = Some(ms);
    }
    fn set_tool_call_timeout(&mut self, id: &str, ms: u64) {
        self.tool_timers.insert(id.into(), ms);
    }
    fn clear_tool_call_timeout(&mut self, id: &str) {
        self.tool_timers.remove(id);
    }
    fn now_ms(&self) -> i64 {
        1_000_000
    }
}

#[test]
fn session_update_handlers_match_ts() {
    let mut f = Vec::new();
    let mut n = 0;
    for c in golden()["handlers"].as_array().unwrap() {
        let transport: Box<dyn TransportHandler> = if c["transport"] == "gemini" {
            Box::new(GeminiTransport)
        } else {
            Box::new(DefaultTransport::new("fake"))
        };
        let mut ctx = FakeCtx {
            transport,
            tools: Default::default(),
            count: 0,
            emitted: vec![],
            idle: None,
            tool_timers: Default::default(),
        };
        for (i, (op, ts)) in c["ops"]
            .as_array()
            .unwrap()
            .iter()
            .zip(c["results"].as_array().unwrap())
            .enumerate()
        {
            ctx.emitted.clear();
            let mut valid = true;
            match op["op"].as_str().unwrap() {
                "update" => match schema::parse(
                    "SessionNotification",
                    &json!({"sessionId": "s", "update": op["update"]}),
                ) {
                    Ok(p) => {
                        if let Some(c) = handlers::dispatch_session_update(&p["update"], &mut ctx) {
                            ctx.count = c;
                        }
                    }
                    Err(_) => valid = false,
                },
                "fire_idle" => {
                    if ctx.idle.take().is_some() {
                        handlers::idle_timeout_fired(&mut ctx);
                    }
                }
                "fire_tool_timeout" => {
                    let id = op["id"].as_str().unwrap();
                    if ctx.tool_timers.remove(id).is_some() {
                        handlers::tool_call_timeout_fired(&mut ctx, id);
                    }
                }
                "prompt_reset" => ctx.count = 0,
                o => panic!("op {o}"),
            }
            let mut active: Vec<&String> = ctx.tools.active.iter().collect();
            active.sort();
            let rs = json!({"valid": valid, "emitted": ctx.emitted, "active": active, "count": ctx.count, "timers": {"idle": ctx.idle, "tools": ctx.tool_timers}});
            diff(
                &format!("handlers {} op#{i} {}", c["name"], op),
                ts,
                &rs,
                &mut f,
            );
            n += 1;
        }
    }
    let h = &golden()["helpers"];
    for c in h["parseArgs"].as_array().unwrap() {
        let input = if c["input"] == "__undefined__" {
            None
        } else {
            Some(&c["input"])
        };
        diff(
            &format!("parseArgs {}", c["input"]),
            &c["output"],
            &Value::Object(handlers::parse_args_from_content(input)),
            &mut f,
        );
        n += 1;
    }
    for c in h["errorDetail"].as_array().unwrap() {
        diff(
            &format!("errorDetail {}", c["input"]),
            &c["output"],
            &json!(handlers::extract_error_detail(Some(&c["input"]))),
            &mut f,
        );
        n += 1;
    }
    finish("handlers", n, f);
}

// ---------------------------------------------------------------- AcpSessionManager

struct FakeEnv(u64);
impl Env for FakeEnv {
    fn now_ms(&mut self) -> i64 {
        5000
    }
    fn create_id(&mut self) -> String {
        self.0 += 1;
        format!("rs-id-{}", self.0)
    }
}

fn norm_envelopes(n: &mut Norm, v: &Value) -> Value {
    let mut v = v.clone();
    for e in v.as_array_mut().unwrap() {
        for k in ["id", "turn"] {
            if let Some(s) = e.get(k).and_then(Value::as_str).map(str::to_owned) {
                e[k] = json!(n.id(&s));
            }
        }
        if let Some(s) = e["ev"]
            .get("call")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            e["ev"]["call"] = json!(n.id(&s));
        }
    }
    v
}

#[test]
fn session_manager_matches_ts() {
    let mut f = Vec::new();
    let mut count = 0;
    for c in golden()["sessionManager"].as_array().unwrap() {
        let mut sm = AcpSessionManager::with_env(Box::new(FakeEnv(0)));
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        for (i, (op, ts)) in c["ops"]
            .as_array()
            .unwrap()
            .iter()
            .zip(c["results"].as_array().unwrap())
            .enumerate()
        {
            let out = match op["op"].as_str().unwrap() {
                "start" => sm.start_turn(),
                "end" => sm.end_turn(
                    serde_json::from_value::<TurnEndStatus>(op["status"].clone()).unwrap(),
                ),
                _ => sm.map_message(
                    &serde_json::from_value::<AgentMessage>(op["msg"].clone()).unwrap(),
                ),
            };
            let rs = norm_envelopes(&mut nr, &serde_json::to_value(out).unwrap());
            diff(
                &format!("sessionManager {} op#{i} {op}", c["name"]),
                &norm_envelopes(&mut nt, ts),
                &rs,
                &mut f,
            );
            count += 1;
        }
    }
    finish("sessionManager", count, f);
}

// ---------------------------------------------------------------- adapter / config metadata

#[test]
fn adapter_and_config_metadata_match_ts() {
    let mut f = Vec::new();
    let mut n = 0;
    for c in golden()["adapter"].as_array().unwrap() {
        let t = if c["agentType"] == "gemini" {
            MobileAgentType::Gemini
        } else {
            MobileAgentType::Opencode
        };
        let a = MessageAdapter {
            agent_type: t,
            include_raw: c["includeRaw"].as_bool().unwrap(),
        };
        let msg: AgentMessage = serde_json::from_value(c["msg"].clone()).unwrap();
        diff(
            &format!("adapter {}", c["msg"]),
            &c["mobile"],
            &a.to_mobile(&msg),
            &mut f,
        );
        n += 1;
    }
    for c in golden()["configMetadata"].as_array().unwrap() {
        let md: Metadata = serde_json::from_value(c["metadata"].clone()).unwrap();
        let s = &c["snapshot"];
        let snap = AcpSessionConfigSnapshot {
            config_options: s["configOptions"].as_array().cloned(),
            modes: Some(s["modes"].clone()).filter(|m| !m.is_null()),
            models: Some(s["models"].clone()).filter(|m| !m.is_null()),
            current_mode_id: s["currentModeId"].as_str().map(str::to_owned),
        };
        let r = serde_json::to_value(merge_acp_session_config_into_metadata(&md, &snap)).unwrap();
        diff(&format!("configMetadata {s}"), &c["result"], &r, &mut f);
        n += 1;
    }
    for c in golden()["configExtract"].as_array().unwrap() {
        let p = &c["input"];
        let rs = json!({"input": p, "configOptions": extract_config_options_from_payload(p), "modeState": extract_mode_state_from_payload(p), "modelState": extract_model_state_from_payload(p), "currentModeId": extract_current_mode_id_from_payload(p)});
        diff(&format!("configExtract {p}"), c, &rs, &mut f);
        n += 1;
    }
    finish("adapter+configMetadata", n, f);
}

// ---------------------------------------------------------------- gemini utils

fn seq_ids() -> IdGen {
    let mut n = 0;
    Box::new(move || {
        n += 1;
        format!("00000000-0000-0000-0000-{n:012}")
    })
}

#[test]
fn gemini_utils_match_ts() {
    let g = &golden()["gemini"];
    let mut f = Vec::new();
    let mut n = 0;
    for c in g["options"].as_array().unwrap() {
        let t = c["input"].as_str().unwrap();
        let (text, options) = parse_options_from_text(t);
        let rs = json!({"input": t, "parsed": {"text": text, "options": options}, "incomplete": has_incomplete_options(t), "xml": format_options_xml(&options)});
        diff(&format!("options {t:?}"), c, &rs, &mut f);
        n += 1;
    }
    {
        let h = &g["history"];
        let mut hist = ConversationHistory::new(4, 60);
        for (op, ts) in h["ops"]
            .as_array()
            .unwrap()
            .iter()
            .zip(h["states"].as_array().unwrap())
        {
            if op[0] == "user" {
                hist.add_user_message(op[1].as_str().unwrap());
            } else {
                hist.add_assistant_message(op[1].as_str().unwrap());
            }
            diff(
                &format!("history {op}"),
                ts,
                &json!({"size": hist.size(), "summary": hist.summary(), "context": hist.context_for_new_session()}),
                &mut f,
            );
            n += 1;
        }
        let mut big = ConversationHistory::default();
        big.add_user_message(&"é".repeat(2100));
        diff(
            "history big",
            &h["big"],
            &json!(big.context_for_new_session()),
            &mut f,
        );
    }
    for (ri, run) in g["reasoning"].as_array().unwrap().iter().enumerate() {
        let mut r = ReasoningProcessor::gemini(seq_ids());
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        for step in run.as_array().unwrap() {
            let (ret, msgs) = match step["op"].as_str().unwrap() {
                "chunk" => (Value::Null, r.process_chunk(step["arg"].as_str().unwrap())),
                "complete" => {
                    let (b, m) = r.complete();
                    (json!(b), m)
                }
                _ => (Value::Null, r.abort()),
            };
            let rs = json!({"op": step["op"], "arg": step["arg"], "ret": ret, "msgs": nr.uuids(&json!(msgs))});
            diff(
                &format!("reasoning run#{ri} {step}"),
                &nt.uuids(step),
                &rs,
                &mut f,
            );
            n += 1;
        }
    }
    {
        let mut d = DiffProcessor::new(seq_ids());
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        for step in g["diff"].as_array().unwrap() {
            let op = &step["op"];
            let s = |v: &Value| {
                if v == "__undefined__" {
                    None
                } else {
                    v.as_str().map(str::to_owned)
                }
            };
            let msgs = match op[0].as_str().unwrap() {
                "fs" => d.process_fs_edit(
                    op[1].as_str().unwrap(),
                    s(&op[2]).as_deref(),
                    s(&op[3]).as_deref(),
                ),
                "tool" => d.process_tool_result(op[1].as_str().unwrap(), Some(&op[2]), "cid"),
                _ => {
                    d.reset();
                    vec![]
                }
            };
            diff(
                &format!("diff {op}"),
                &nt.uuids(&step["msgs"]),
                &nr.uuids(&json!(msgs)),
                &mut f,
            );
            n += 1;
        }
    }
    {
        let t = &g["transport"];
        let gt = GeminiTransport;
        let dt = DefaultTransport::new("x");
        for c in t["determine"].as_array().unwrap() {
            let out = gt.determine_tool_name(
                c["name"].as_str().unwrap(),
                c["id"].as_str().unwrap(),
                &c["input"],
                ToolNameContext::default(),
            );
            diff(&format!("determine {c}"), &c["out"], &json!(out), &mut f);
            n += 1;
        }
        for c in t["extract"].as_array().unwrap() {
            diff(
                &format!("extract {c}"),
                &c["out"],
                &json!(gt.extract_tool_name_from_id(c["id"].as_str().unwrap())),
                &mut f,
            );
            n += 1;
        }
        for c in t["investigation"].as_array().unwrap() {
            let (id, k) = (c["id"].as_str().unwrap(), c["kind"].as_str());
            let rs = json!({"id": id, "kind": c["kind"], "out": gt.is_investigation_tool(id, k), "timeout": gt.tool_call_timeout_ms(id, k), "defaultTimeout": dt.tool_call_timeout_ms(id, k)});
            diff(&format!("investigation {c}"), c, &rs, &mut f);
            n += 1;
        }
        let set = std::collections::HashSet::new();
        for c in t["stderr"].as_array().unwrap() {
            let r = gt.handle_stderr(
                c["text"].as_str().unwrap(),
                &StderrContext {
                    active_tool_calls: &set,
                    has_active_investigation: c["inv"].as_bool().unwrap(),
                },
            );
            let mut o = Map::new();
            o.insert(
                "message".into(),
                r.message.map(|m| m.to_value()).unwrap_or(Value::Null),
            );
            if let Some(s) = r.suppress {
                o.insert("suppress".into(), json!(s));
            }
            diff(&format!("stderr {c}"), &c["out"], &Value::Object(o), &mut f);
            n += 1;
        }
        for c in t["filter"].as_array().unwrap() {
            let l = c["line"].as_str().unwrap();
            diff(
                &format!("filter {l:?}"),
                c,
                &json!({"line": l, "gemini": gt.filter_stdout_line(l), "def": dt.filter_stdout_line(l)}),
                &mut f,
            );
            n += 1;
        }
    }
    finish("gemini utils", n, f);
}

// ---------------------------------------------------------------- permission handlers

fn norm_state(v: &Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| {
                    (
                        k.clone(),
                        if k == "createdAt" || k == "completedAt" {
                            json!("T")
                        } else {
                            norm_state(x)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(norm_state).collect()),
        o => o.clone(),
    }
}

#[tokio::test]
async fn permission_handlers_match_ts() {
    let mut f = Vec::new();
    let mut n = 0;
    for c in golden()["permissions"].as_array().unwrap() {
        let flavor = if c["flavor"] == "gemini" {
            Flavor::Gemini
        } else {
            Flavor::Generic
        };
        let (h, mut rx) = PermissionHandler::detached("[x]", flavor);
        let mut state = AgentState::default();
        let outcomes: Arc<Mutex<Vec<Value>>> = Default::default();
        for (i, (op, ts)) in c["ops"]
            .as_array()
            .unwrap()
            .iter()
            .zip(c["results"].as_array().unwrap())
            .enumerate()
        {
            match op["op"].as_str().unwrap() {
                "request" => {
                    let id = op["id"].as_str().unwrap().to_owned();
                    let fut = h.handle_tool_call_registered(
                        id.clone(),
                        op["tool"].as_str().unwrap().into(),
                        op["input"].clone(),
                    );
                    let o = outcomes.clone();
                    tokio::spawn(async move {
                        let r = fut.await;
                        o.lock().unwrap().push(match r {
                            Ok(d) => json!({"id": id, "ok": d.as_str()}),
                            Err(e) => json!({"id": id, "err": e}),
                        });
                    });
                }
                "respond" => {
                    h.respond(serde_json::from_value::<PermissionResponse>(op.clone()).unwrap())
                }
                "reset" => h.reset(op["reason"].as_str().unwrap_or("Session reset")),
                "abort_all" => h.abort_all(),
                "mode" => h.set_permission_mode(
                    PermissionMode::parse(op["mode"].as_str().unwrap()).unwrap(),
                ),
                o => panic!("{o}"),
            }
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            while let Ok(u) = rx.try_recv() {
                state = u(state);
            }
            let rs = json!({"state": norm_state(&serde_json::to_value(&state).unwrap()), "outcomes": outcomes.lock().unwrap().clone()});
            let ts = json!({"state": norm_state(&ts["state"]), "outcomes": ts["outcomes"]});
            diff(
                &format!("permissions {} op#{i} {op}", c["name"]),
                &ts,
                &rs,
                &mut f,
            );
            n += 1;
        }
    }
    finish("permissions", n, f);
}

// ---------------------------------------------------------------- process scenarios

type Events = Arc<Mutex<Vec<Value>>>;

struct Scripted {
    events: Events,
    decisions: Mutex<Vec<String>>,
}

impl AcpPermissionHandler for Scripted {
    fn handle_tool_call(
        &self,
        id: String,
        name: String,
        input: Value,
    ) -> BoxFuture<Result<PermissionDecision, String>> {
        self.events
            .lock()
            .unwrap()
            .push(json!({"permission": {"id": id, "name": name, "input": input}}));
        let d = {
            let mut q = self.decisions.lock().unwrap();
            if q.is_empty() {
                "approved".to_owned()
            } else {
                q.remove(0)
            }
        };
        Box::pin(async move {
            Ok(match d.as_str() {
                "approved" => PermissionDecision::Approved,
                "approved_for_session" => PermissionDecision::ApprovedForSession,
                "denied" => PermissionDecision::Denied,
                "abort" => PermissionDecision::Abort,
                _ => return Err("Session reset".to_owned()),
            })
        })
    }
}

fn err_value(e: &AcpError) -> Value {
    match e {
        AcpError::Rpc { .. } => json!({"rpc": e.to_value()}),
        other => json!({"message": other.message()}),
    }
}

fn normalize_received(v: &[Value]) -> Vec<Value> {
    v.iter()
        .map(|r| {
            let mut r = r.clone();
            if let Some(e) = r["recv"].get_mut("error") {
                if e["code"] == -32602 {
                    e.as_object_mut().unwrap().remove("data");
                }
            }
            r
        })
        .collect()
}

async fn run_process_case(c: &Value, pkg_version: &str) -> (Vec<Value>, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let scenario = dir.path().join("scenario.json");
    let log = dir.path().join("received.log");
    let mut sc = c["scenario"].clone();
    if let Some(s) = c.get("session_id") {
        sc["session_id"] = s.clone();
    }
    std::fs::write(&scenario, sc.to_string()).unwrap();
    let agent = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_acp_agent.py");
    let events: Events = Default::default();
    let (command, args) = match c["command"].as_str() {
        Some(cmd) => (cmd.to_owned(), vec![]),
        None => (
            "python3".to_owned(),
            vec![
                agent.display().to_string(),
                scenario.display().to_string(),
                log.display().to_string(),
            ],
        ),
    };
    let mut o = AcpBackendOptions::new("fake", "/tmp", command, args);
    if c["transport"] == "gemini" {
        o.transport = Arc::new(GeminiTransport);
    }
    o.client_version = pkg_version.to_owned();
    o.mcp_servers = vec![McpServerSpec::Stdio {
        name: "happy".into(),
        config: McpServerConfig {
            command: "/usr/bin/happy-mcp".into(),
            args: vec!["--url".into(), "http://127.0.0.1:1/".into()],
            env: vec![],
        },
    }];
    if c["changeTitle"] == true {
        o.has_change_title_instruction = Some(Arc::new(|p: &str| p.contains("change_title")));
    }
    if c["noHandler"] != true {
        let decisions = c["decisions"]
            .as_array()
            .map(|a| a.iter().map(|d| d.as_str().unwrap().to_owned()).collect())
            .unwrap_or_default();
        o.permission_handler = Some(Arc::new(Scripted {
            events: events.clone(),
            decisions: Mutex::new(decisions),
        }));
    }
    let b = AcpBackend::new(o);
    {
        let ev = events.clone();
        b.on_message(move |m| ev.lock().unwrap().push(json!({"msg": m.to_value()})));
    }
    for a in c["actions"].as_array().unwrap() {
        let op = a["op"].as_str().unwrap();
        let r: Result<Value, AcpError> = match op {
            "start" => b.start_session(None).await.map(|_| Value::Null),
            "prompt" => b
                .send_prompt("x", a["text"].as_str().unwrap())
                .await
                .map(|_| Value::Null),
            "wait_complete" => b
                .wait_for_response_complete(a["ms"].as_u64().unwrap())
                .await
                .map(|_| Value::Null),
            "sleep" => {
                tokio::time::sleep(std::time::Duration::from_millis(a["ms"].as_u64().unwrap()))
                    .await;
                continue;
            }
            "set_config_option" => Ok(json!(
                b.set_session_config_option(
                    a["id"].as_str().unwrap(),
                    a["value"].as_str().unwrap()
                )
                .await
            )),
            "set_mode" => Ok(json!(b.set_session_mode(a["id"].as_str().unwrap()).await)),
            "set_model" => Ok(json!(b.set_session_model(a["id"].as_str().unwrap()).await)),
            "cancel" => {
                b.cancel("x").await;
                Ok(Value::Null)
            }
            "dispose" => {
                b.dispose().await;
                Ok(Value::Null)
            }
            o => panic!("{o}"),
        };
        let e = match r {
            Ok(v) => json!({"result": op, "ok": v}),
            Err(e) => json!({"result": op, "error": err_value(&e)}),
        };
        events.lock().unwrap().push(e);
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let received: Vec<Value> = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let ev = events.lock().unwrap().clone();
    (ev, received)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backend_process_scenarios_match_ts() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping: python3 not found");
        return;
    }
    let g = golden();
    let pkg = g["pkgVersion"].as_str().unwrap().to_owned();
    let cases = g["process"].as_array().unwrap().clone();
    let runs = cases.iter().map(|c| {
        let (c, pkg) = (c.clone(), pkg.clone());
        tokio::spawn(async move { (c.clone(), run_process_case(&c, &pkg).await) })
    });
    let mut f = Vec::new();
    let mut n = 0;
    for r in runs.collect::<Vec<_>>() {
        let (c, (events, received)) = r.await.unwrap();
        let (mut nt, mut nr) = (Norm::default(), Norm::default());
        let ts_ev: Vec<Value> = c["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| nt.uuids(e))
            .collect();
        let rs_ev: Vec<Value> = events.iter().map(|e| nr.uuids(e)).collect();
        diff(
            &format!("process {} events", c["name"]),
            &json!(ts_ev),
            &json!(rs_ev),
            &mut f,
        );
        diff(
            &format!("process {} received", c["name"]),
            &json!(normalize_received(c["received"].as_array().unwrap())),
            &json!(normalize_received(&received)),
            &mut f,
        );
        n += 2;
    }
    finish("process", n, f);
}
