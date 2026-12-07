//! Golden tests against outputs recorded from the real happy-cli TypeScript code
//! (`tests/fixtures/golden.json`, regenerated with
//! `HAPPY_HOME_DIR=$(mktemp -d) CODEX_GOLDEN_IMAGES=$(mktemp -d) TSX_TSCONFIG_PATH=~/projects/happy/packages/happy-cli/tsconfig.json tsx tests/golden/gen.mts build tests/fixtures/golden.json`).
//! Covers the cases of `sessionProtocolMapper.test.ts`, `threadImageBackfill.test.ts`,
//! `codexAppServerClient.test.ts` (notification translation + approvals), `codexGoalStatus`,
//! `codexPrompt`, `executionPolicy`, `cliArgs`, `codexThreadFork`, `imageInput` tests, the
//! runCodex event pipeline, and extra edge cases.

mod common;

use serde_json::Value;

#[tokio::test]
async fn golden_cases_match_typescript() {
    let golden: Value = serde_json::from_str(include_str!("fixtures/golden.json")).unwrap();
    let cases = golden["cases"].as_array().unwrap();
    let mut failures = Vec::new();
    let (mut ops, mut outputs) = (0, 0);
    for case in cases {
        let ts = case["results"].as_array().unwrap();
        ops += ts.len();
        match common::compare_case(case, ts).await {
            Ok(n) => outputs += n,
            Err(e) => failures.push(format!("[{}] {e}", case["name"].as_str().unwrap())),
        }
    }
    let _ = std::fs::remove_dir_all(common::image_dir());
    eprintln!("golden: {} cases, {ops} ops, {outputs} outputs compared", cases.len());
    assert!(failures.is_empty(), "{} failing case(s):\n{}", failures.len(), failures.join("\n"));
    assert!(cases.len() >= 40);
}
