use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn control() -> Command {
    Command::new(env!("CARGO_BIN_EXE_photo_control"))
}

fn json_request(root: &Path, name: &str, value: Value) -> std::path::PathBuf {
    let path = root.join(name);
    fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    path
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "exit {:?}; stderr: {}; stdout: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
}

#[test]
fn legacy_cli_still_renders_and_refuses_to_overwrite() {
    let temp = tempfile::tempdir().unwrap();
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/exposure_reference_input.png");
    let original = fs::read(&source).unwrap();
    let request = json_request(
        temp.path(),
        "v1.json",
        json!({
            "source": source,
            "output_dir": "v1",
            "variants": [{ "name": "check", "adjustments": { "exposure": 0.3 } }]
        }),
    );
    let output = control().arg(&request).output().unwrap();
    assert_success(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["source_unchanged"], true);
    let saved = fs::read(temp.path().join("v1/response.json")).unwrap();
    let retry = control().arg(&request).output().unwrap();
    assert!(!retry.status.success());
    assert_eq!(
        fs::read(temp.path().join("v1/response.json")).unwrap(),
        saved
    );
    assert_eq!(fs::read(source).unwrap(), original);
}

#[test]
fn mcp_stdio_negotiates_and_lists_real_workbench_tools() {
    let mut child = control()
        .args(["mcp", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in [
        json!({
            "jsonrpc":"2.0", "id":1, "method":"initialize",
            "params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"chromora-test","version":"0.1"}}
        }),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    ] {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_success(&output);
    let rows = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("stdout must be JSON-RPC only"))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2, "notifications must not produce replies");
    let init = rows.iter().find(|v| v["id"] == 1).unwrap();
    assert!(init["result"]["protocolVersion"].is_string());
    let list = rows.iter().find(|v| v["id"] == 2).unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    for required in [
        "chromora_get_context",
        "chromora_match_reference",
        "chromora_patch_draft",
        "chromora_apply_draft",
    ] {
        let tool = tools
            .iter()
            .find(|v| v["name"] == required)
            .expect(required);
        assert_eq!(tool["inputSchema"]["type"], "object");
    }
}

#[test]
fn offline_match_keeps_locked_exposure_and_writes_editable_assets() {
    let temp = tempfile::tempdir().unwrap();
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/exposure_reference_input.png");
    let reference = source.with_file_name("exposure_reference_plus_1ev.png");
    let original = fs::read(&source).unwrap();
    let original_reference = fs::read(&reference).unwrap();
    let request = json_request(
        temp.path(),
        "match.json",
        json!({
            "source": source,
            "reference": reference,
            "output_dir": "match",
            "mode": "style",
            "strength": 0.7,
            "locked": ["exposure"],
            "adjustments": {"exposure": 0.25},
            "preview_long_edge": 512
        }),
    );
    let output = control().arg("match").arg(&request).output().unwrap();
    assert_success(&output);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["interface_version"], 2);
    assert_eq!(report["mode"], "style");
    assert_eq!(report["applied"], false);
    assert!((report["settings"]["exposure"].as_f64().unwrap() - 0.25).abs() < 1e-6);
    let dir = temp.path().join("match");
    image::open(dir.join("preview.png")).unwrap();
    let _: Value = serde_json::from_slice(&fs::read(dir.join("edit.chromora")).unwrap()).unwrap();
    let report_bytes = fs::read(dir.join("response.json")).unwrap();
    let retry = control().arg("match").arg(&request).output().unwrap();
    assert!(!retry.status.success());
    assert_eq!(fs::read(dir.join("response.json")).unwrap(), report_bytes);
    assert_eq!(fs::read(source).unwrap(), original);
    assert_eq!(fs::read(reference).unwrap(), original_reference);
}
