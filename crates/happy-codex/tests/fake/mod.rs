//! Per-test wrapper around `tests/fake_codex/codex` (isolated log / state / version).

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use serde_json::Value;

pub struct FakeCodex {
    pub dir: tempfile::TempDir,
    pub program: PathBuf,
}

impl FakeCodex {
    pub fn new(version: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_codex/codex");
        let program = dir.path().join("codex");
        let script = format!(
            "#!/bin/sh\nexport FAKE_CODEX_VERSION='{version}'\nexport FAKE_CODEX_LOG='{}'\nexport FAKE_CODEX_STATE='{}'\nexec python3 '{}' \"$@\"\n",
            dir.path().join("log.jsonl").display(),
            dir.path().join("state.json").display(),
            fake.display()
        );
        std::fs::write(&program, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { dir, program }
    }

    /// Every JSON-RPC message the fake received so far.
    pub fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.path().join("log.jsonl")).unwrap_or_default().lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    pub fn requests(&self, method: &str) -> Vec<Value> {
        self.log().into_iter().filter(|m| m["method"] == method).collect()
    }

    /// Responses we sent to the fake's server requests.
    pub fn responses(&self) -> Vec<Value> {
        self.log().into_iter().filter(|m| m.get("method").is_none()).collect()
    }
}
