//! Golden tests against outputs recorded from the real happy-cli TypeScript code
//! (`tests/fixtures/golden.json`, regenerated with
//! `tsx tests/golden/gen.mts build tests/fixtures/golden.json`). Covers the cases of
//! `sessionProtocolMapper.test.ts` / `sdkToLogConverter.test.ts`, extra edge cases, and every
//! fixture under `happy-cli/src/claude/__fixtures__` and `claude/utils/__fixtures__`.

mod common;

use serde_json::Value;

#[test]
fn golden_cases_match_typescript() {
    let golden: Value = serde_json::from_str(include_str!("fixtures/golden.json")).unwrap();
    let cases = golden["cases"].as_array().unwrap();
    let mut failures = Vec::new();
    let (mut ops, mut outputs) = (0, 0);
    for case in cases {
        let ts = case["results"].as_array().unwrap();
        ops += ts.len();
        match common::compare_case(case, ts) {
            Ok(n) => outputs += n,
            Err(e) => failures.push(format!("[{}] {e}", case["name"].as_str().unwrap())),
        }
    }
    eprintln!("golden: {} cases, {ops} ops, {outputs} envelopes/lines compared", cases.len());
    assert!(failures.is_empty(), "{} failing case(s):\n{}", failures.len(), failures.join("\n"));
    assert!(cases.len() >= 60);
}
