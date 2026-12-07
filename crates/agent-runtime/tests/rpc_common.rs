use agent_runtime::rpc_common::*;
use base64::Engine;
use happy_client::rpc::RpcRegistry;
use happy_protocol::{EncryptionKey, Variant};
use serde_json::{json, Value};

async fn call(rpc: &RpcRegistry, key: &EncryptionKey, method: &str, params: Value) -> Value {
    let enc = key.encrypt_b64(&params);
    key.decrypt_b64(&rpc.handle(&rpc.prefixed(method), &enc).await).unwrap()
}

#[test]
fn path_validation() {
    let wd = std::path::Path::new("/work/proj");
    assert!(validate_path("src/a.rs", Some(wd)).is_ok());
    assert_eq!(validate_path(".", Some(wd)).unwrap(), std::path::PathBuf::from("/work/proj"));
    assert!(validate_path("../other", Some(wd)).unwrap_err().contains("outside the working directory"));
    assert!(validate_path("/work/project2/x", Some(wd)).is_err(), "prefix sibling is outside");
    assert!(validate_path("/etc/passwd", None).is_ok(), "machine scope is unconfined");
}

#[tokio::test]
async fn handlers_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let wd = dir.path().to_path_buf();
    let key = EncryptionKey::new([7; 32], Variant::DataKey);
    let rpc = RpcRegistry::new("sid", key.clone());
    register(&rpc, Some(wd.clone()), None);
    let b64 = |s: &[u8]| base64::engine::general_purpose::STANDARD.encode(s);

    // writeFile: new file, then hash-guarded overwrite, then conflict detection.
    let r = call(&rpc, &key, "writeFile", json!({"path": "a.txt", "content": b64(b"one"), "expectedHash": null})).await;
    assert_eq!(r["success"], true);
    let h1 = r["hash"].as_str().unwrap().to_owned();
    let r = call(&rpc, &key, "writeFile", json!({"path": "a.txt", "content": b64(b"two"), "expectedHash": null})).await;
    assert_eq!(r["error"], "File already exists but was expected to be new");
    let r = call(&rpc, &key, "writeFile", json!({"path": "a.txt", "content": b64(b"two"), "expectedHash": h1})).await;
    assert_eq!(r["success"], true);
    let r = call(&rpc, &key, "writeFile", json!({"path": "a.txt", "content": b64(b"3"), "expectedHash": "deadbeef"})).await;
    assert!(r["error"].as_str().unwrap().starts_with("File hash mismatch. Expected: deadbeef"));
    let r = call(&rpc, &key, "readFile", json!({"path": "a.txt"})).await;
    assert_eq!(r["content"], b64(b"two"));
    let r = call(&rpc, &key, "readFile", json!({"path": "/etc/passwd"})).await;
    assert_eq!(r["success"], false);

    // bash: ok, failure exit code, timeout, cwd confinement.
    let r = call(&rpc, &key, "bash", json!({"command": "echo hi; echo err >&2", "cwd": "."})).await;
    assert_eq!((r["success"].clone(), r["stdout"].clone(), r["stderr"].clone(), r["exitCode"].clone()), (json!(true), json!("hi\n"), json!("err\n"), json!(0)));
    let r = call(&rpc, &key, "bash", json!({"command": "exit 7"})).await;
    assert_eq!((r["success"].clone(), r["exitCode"].clone()), (json!(false), json!(7)));
    let r = call(&rpc, &key, "bash", json!({"command": "sleep 5", "timeout": 200})).await;
    assert_eq!((r["error"].clone(), r["exitCode"].clone()), (json!("Command timed out"), json!(-1)));
    let r = call(&rpc, &key, "bash", json!({"command": "pwd", "cwd": "/tmp/../etc"})).await;
    assert!(r["error"].as_str().unwrap().contains("Access denied"));

    // listDirectory / getDirectoryTree: directories first.
    std::fs::create_dir(wd.join("zdir")).unwrap();
    std::fs::write(wd.join("zdir/inner.txt"), "x").unwrap();
    std::fs::write(wd.join("B.txt"), "x").unwrap();
    let r = call(&rpc, &key, "listDirectory", json!({"path": "."})).await;
    let names: Vec<&str> = r["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["zdir", "a.txt", "B.txt"]);
    let r = call(&rpc, &key, "getDirectoryTree", json!({"path": ".", "maxDepth": 1})).await;
    let t = &r["tree"];
    assert_eq!(t["children"][0]["name"], "zdir");
    assert!(t["children"][0].get("children").is_none(), "depth limit");
    let r = call(&rpc, &key, "getDirectoryTree", json!({"path": ".", "maxDepth": -1})).await;
    assert_eq!(r["error"], "maxDepth must be non-negative");

    // ripgrep via PATH (skip if not installed).
    if std::process::Command::new("rg").arg("--version").output().is_ok() {
        let r = call(&rpc, &key, "ripgrep", json!({"args": ["--files"], "cwd": "."})).await;
        assert_eq!(r["success"], true);
        assert!(r["stdout"].as_str().unwrap().contains("inner.txt"));
    }
    // unknown method
    let r = call(&rpc, &key, "nope", json!({})).await;
    assert_eq!(r, json!({"error": "Method not found"}));
}
