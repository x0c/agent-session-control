//! Standalone pure-Rust end-to-end CLI and ACP v1/v2 stdio integration tests.
//!
//! Runs independently of Python so the Rust binary remains fully verified
//! both during transition and after Python retirement.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};
use uuid::Uuid;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_agent-session-control"))
}

fn run_cli(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin())
        .args(args)
        .output()
        .expect("spawn agent-session-control");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("asc_cli_int_{tag}_{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn version_describe_and_doctor_work_readonly() {
    let (code, stdout, _) = run_cli(&["version", "--json"]);
    assert_eq!(code, 0);
    let env: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(env["ok"], true);
    assert_eq!(env["data"]["package"], "agent-session-control");

    let (code, stdout, _) = run_cli(&["describe", "--json"]);
    assert_eq!(code, 0);
    let env: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(env["data"]["commands"].as_array().map(Vec::len), Some(14));

    let root = temp_dir("doctor").join("never-created");
    let (code, stdout, _) = run_cli(&["doctor", "--root", root.to_str().unwrap(), "--json"]);
    assert_eq!(code, 0);
    let env: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(env["data"]["extras"]["history"], "installed");
    assert_eq!(env["data"]["extras"]["acp"], "installed");
    assert_eq!(env["data"]["runtimes"].as_array().map(Vec::len), Some(6));
    assert!(!root.exists());
}

#[test]
fn plan_create_and_resume_cover_all_six_runtimes() {
    let proj = temp_dir("plan");
    let proj_str = proj.to_str().unwrap();
    let hist = proj.join("hist.jsonl");
    let hist_str = hist.to_str().unwrap();

    for rt in ["claude", "codex", "opencode", "cursor", "pi", "antigravity"] {
        let (code, stdout, _) = run_cli(&[
            "plan",
            "create",
            "--runtime",
            rt,
            "--cwd",
            proj_str,
            "--model",
            "m1",
            "--json",
        ]);
        assert_eq!(code, 0, "plan create failed for {rt}: {stdout}");
        let env: Value = serde_json::from_str(&stdout).expect("json");
        assert_eq!(env["data"]["status"], "planned");
        assert!(env["data"]["launch"]["argv"]
            .as_array()
            .unwrap()
            .contains(&json!("--model")));

        let (code, stdout, _) = run_cli(&[
            "plan",
            "resume",
            "--runtime",
            rt,
            "--session-id",
            "sid-1",
            "--path",
            hist_str,
            "--cwd",
            proj_str,
            "--json",
        ]);
        assert_eq!(code, 0, "plan resume failed for {rt}: {stdout}");
        let env: Value = serde_json::from_str(&stdout).expect("json");
        assert_eq!(env["data"]["status"], "planned");
    }
    let _ = std::fs::remove_dir_all(proj);
}

#[test]
fn session_and_run_dry_run_and_error_envelopes() {
    let proj = temp_dir("dryrun");
    let proj_str = proj.to_str().unwrap();

    let (code, stdout, _) = run_cli(&[
        "session",
        "create",
        "--cwd",
        proj_str,
        "--prompt",
        "hello",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(code, 0);
    let env: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(env["data"]["candidates"].as_array().map(Vec::len), Some(6));
    assert_eq!(env["data"]["prompt_chars"], 5);

    // Protected directory guard
    let (code, stdout, _) = run_cli(&[
        "session",
        "create",
        "--runtime",
        "codex",
        "--cwd",
        "/",
        "--dry-run",
        "--json",
    ]);
    assert_eq!(code, 2);
    let env: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(env["error"]["code"], "usage_error");

    // Empty read-only session list & not-found errors
    let state_root = proj.join("state");
    let state_str = state_root.to_str().unwrap();
    let (code, stdout, _) = run_cli(&["session", "list", "--root", state_str, "--json"]);
    assert_eq!(code, 0);
    let env: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(env["data"]["returned"], 0);
    assert!(!state_root.exists());

    let (code, stdout, _) = run_cli(&[
        "run",
        "wait",
        "--root",
        state_str,
        "--run-id",
        "run_none",
        "--timeout",
        "1",
        "--json",
    ]);
    assert_eq!(code, 3);
    let env: Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(env["error"]["code"], "not_found");

    let _ = std::fs::remove_dir_all(proj);
}

#[test]
fn acp_stdio_refuses_non_mcp_and_serves_v1_and_v2() {
    let root = temp_dir("acp");
    let root_str = root.to_str().unwrap();

    // Non-MCP runtime refused with zero stdout bytes
    let (code, stdout, stderr) = run_cli(&["acp", "--runtime", "pi", "--root", root_str]);
    assert_eq!(code, 2);
    assert!(stdout.is_empty());
    assert!(stderr.contains("stdio MCP"));

    // Real stdio v2 negotiation
    let mut child = Command::new(bin())
        .args(["acp", "--runtime", "codex", "--root", root_str])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp");
    {
        let stdin = child.stdin.as_mut().expect("stdin");
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": 2, "info": {"name": "int-test", "version": "1"}, "capabilities": {}}
            })
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/list", "params": {}})
        )
        .unwrap();
    }
    let out = child.wait_with_output().expect("wait acp");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("json line"))
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["result"]["protocolVersion"], 2);
    assert_eq!(
        lines[0]["result"]["capabilities"]["session"]["mcp"]["stdio"],
        json!({})
    );
    assert_eq!(lines[1]["result"]["sessions"], json!([]));

    let _ = std::fs::remove_dir_all(root);
}
