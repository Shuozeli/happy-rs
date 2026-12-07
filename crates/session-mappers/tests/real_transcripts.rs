//! Differential test on real Claude Code transcripts (private data: nothing is stored in the repo).
//!
//! When the happy checkout (`$HAPPY_ROOT`, default `~/projects/happy`) with `tsx`, and the
//! transcript directory (`$SESSION_MAPPERS_TRANSCRIPTS`, e.g. `~/.claude/projects/<project>`;
//! skipped when unset) exist, this picks up to 4 main transcripts
//! that spawn subagents (Agent/Task tool), builds one stream per transcript (first 3000 lines,
//! with each subagent's own sidechain transcript spliced in right after the Agent/Task tool_use
//! whose prompt it answers, capped at 300 lines each), writes the streams to a temp dir, runs them
//! through the real TypeScript mapper + converter via `tests/golden/gen.mts run`, and compares
//! every produced envelope / line with the Rust port in memory. Skips (passes) otherwise.

mod common;

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{json, Value};

const MAIN_CAP: usize = 3000;
const SUB_CAP: usize = 300;
const MAX_STREAMS: usize = 4;

fn read_lines(path: &Path, cap: usize) -> Vec<Value> {
    let text = fs::read_to_string(path).unwrap_or_default();
    // Lines serde_json cannot represent (e.g. lone surrogate escapes) are skipped for both sides.
    text.lines().take(cap).filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn trimmed_prompt(v: &Value) -> Option<String> {
    v.as_str().map(|s| session_mappers::js::trim(s).to_owned()).filter(|s| !s.is_empty())
}

/// Subagent tool_use prompts in an assistant line.
fn subagent_prompts(line: &Value) -> Vec<String> {
    let Some(blocks) = line.pointer("/message/content").and_then(Value::as_array) else { return vec![] };
    blocks
        .iter()
        .filter(|b| b["type"] == "tool_use" && (b["name"] == "Agent" || b["name"] == "Task"))
        .filter_map(|b| trimmed_prompt(&b["input"]["prompt"]))
        .collect()
}

/// (root prompt, path) of each subagent transcript of a session.
fn subagent_transcripts(main: &Path) -> Vec<(String, PathBuf)> {
    let dir = main.with_extension("").join("subagents");
    let Ok(rd) = fs::read_dir(&dir) else { return vec![] };
    let mut files: Vec<PathBuf> =
        rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|e| e == "jsonl")).collect();
    files.sort();
    files
        .into_iter()
        .filter_map(|f| {
            let mut first_line = String::new();
            BufReader::new(fs::File::open(&f).ok()?).read_line(&mut first_line).ok()?;
            let first: Value = serde_json::from_str(&first_line).ok()?;
            let prompt = trimmed_prompt(first.pointer("/message/content")?)?;
            Some((prompt, f))
        })
        .collect()
}

/// Main transcript with matching subagent transcripts spliced in; returns (stream, #spliced).
fn build_stream(main: &Path) -> (Vec<Value>, usize) {
    let mut subs = subagent_transcripts(main);
    let mut out = Vec::new();
    let mut spliced = 0;
    for line in read_lines(main, MAIN_CAP) {
        let prompts = subagent_prompts(&line);
        out.push(line);
        for p in prompts {
            if let Some(i) = subs.iter().position(|(sp, _)| *sp == p) {
                out.extend(read_lines(&subs.remove(i).1, SUB_CAP));
                spliced += 1;
            }
        }
    }
    (out, spliced)
}

#[test]
fn real_transcripts_match_typescript() {
    let Some((tsx, path)) = common::tsx() else {
        eprintln!("SKIP: tsx / happy checkout not found");
        return;
    };
    let Some(dir) = std::env::var_os("SESSION_MAPPERS_TRANSCRIPTS").map(PathBuf::from) else {
        eprintln!("SKIP: set SESSION_MAPPERS_TRANSCRIPTS to a ~/.claude/projects/<project> dir");
        return;
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        eprintln!("SKIP: transcript dir {} not found", dir.display());
        return;
    };
    let mut mains: Vec<PathBuf> =
        rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|e| e == "jsonl")).collect();
    mains.sort();

    // Rank by number of subagent transcripts spliced into the capped stream (cheap prefilter:
    // needs a subagents dir and an Agent/Task tool_use within the cap).
    let mut streams: Vec<(usize, String, Vec<Value>)> = mains
        .iter()
        .filter(|m| {
            m.with_extension("").join("subagents").is_dir()
                && fs::read_to_string(m).is_ok_and(|t| {
                    t.lines().take(MAIN_CAP).any(|l| l.contains("\"name\":\"Agent\"") || l.contains("\"name\":\"Task\""))
                })
        })
        .filter_map(|m| {
            let (stream, spliced) = build_stream(m);
            (spliced > 0).then(|| (spliced, m.file_name().unwrap().to_string_lossy().into_owned(), stream))
        })
        .collect();
    streams.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    streams.truncate(MAX_STREAMS);
    if streams.is_empty() {
        eprintln!("SKIP: no transcripts with subagents in {}", dir.display());
        return;
    }

    let mut cases = Vec::new();
    for (_, name, stream) in &streams {
        let mut ops: Vec<Value> = stream.iter().map(|m| json!({ "op": "map", "msg": m })).collect();
        ops.push(json!({ "op": "close", "status": "completed" }));
        cases.push(json!({ "name": format!("mapper {name}"), "kind": "mapper", "ops": ops }));
        // The same lines fed to the SDK converter as SDK messages.
        let ops: Vec<Value> = stream.iter().map(|m| json!({ "op": "convert", "msg": m })).collect();
        let context = json!({ "sessionId": "real", "cwd": "/real", "version": "1.0.0", "gitBranch": "main" });
        cases.push(json!({ "name": format!("converter {name}"), "kind": "converter", "context": context, "ops": ops }));
    }

    let tmp = tempfile::tempdir().unwrap();
    let cases_path = tmp.path().join("cases.json");
    let out_path = tmp.path().join("out.json");
    fs::write(&cases_path, serde_json::to_vec(&cases).unwrap()).unwrap();
    let gen = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/gen.mts");
    let status = Command::new(&tsx)
        .arg(&gen)
        .arg("run")
        .arg(&cases_path)
        .arg(&out_path)
        .env("PATH", path)
        .env("HAPPY_ROOT", common::happy_root())
        .status()
        .expect("spawn tsx");
    assert!(status.success(), "tsx gen.mts run failed");
    let ts: Vec<Vec<Value>> = serde_json::from_slice(&fs::read(&out_path).unwrap()).unwrap();

    let mut failures = Vec::new();
    let mut total_lines = 0;
    let mut subagent_envs = 0;
    for (case, ts_results) in cases.iter().zip(&ts) {
        let name = case["name"].as_str().unwrap();
        let lines = case["ops"].as_array().unwrap().iter().filter(|o| o["op"] != "close").count();
        total_lines += lines;
        if case["kind"] == "mapper" {
            let ids: HashSet<&str> = ts_results
                .iter()
                .flat_map(|r| r["envelopes"].as_array().into_iter().flatten())
                .filter_map(|e| e["subagent"].as_str())
                .collect();
            subagent_envs += ts_results
                .iter()
                .flat_map(|r| r["envelopes"].as_array().into_iter().flatten())
                .filter(|e| e.get("subagent").is_some())
                .count();
            eprintln!("  {name}: {lines} lines, {} distinct subagents", ids.len());
        }
        match common::compare_case(case, ts_results) {
            Ok(n) => eprintln!("  {name}: {lines} lines, {n} envelopes/lines identical"),
            Err(e) => failures.push(format!("[{name}] {e}")),
        }
    }
    eprintln!("real transcripts: {} streams, {total_lines} input lines compared, {subagent_envs} subagent envelopes", streams.len());
    assert!(failures.is_empty(), "{} failing stream(s):\n{}", failures.len(), failures.join("\n"));
}
