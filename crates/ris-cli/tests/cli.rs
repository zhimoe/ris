use serde_json::Value;
use std::path::Path;
use std::process::Command;

fn run(ws: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_ris"))
        .args(args)
        .current_dir(ws)
        .env("RIS_HOME", ws.join("home"))
        .output()
        .expect("failed to run ris");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn isolate(ws: &Path) -> String {
    let no_cfg = ws.join("none.toml");
    no_cfg.display().to_string()
}

#[test]
fn run_mock_text_and_json_streams() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("data");
    let data_s = data.display().to_string();
    let cfg = isolate(ws.path());
    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "hello cli",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Mock reply received: hello cli"), "{out}");
    assert!(
        !err.contains("Mock reply"),
        "assistant text goes to stdout, not stderr: {err}"
    );

    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--json",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "json hi",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let events = parse_jsonl(&out);
    assert!(events.len() > 5);
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[1] > w[0]));
    let done = events
        .iter()
        .find(|e| e["type"] == "turn_completed")
        .expect("turn_completed event");
    assert_eq!(done["status"], "completed");
    assert!(events.iter().any(|e| e["type"] == "item_completed"
        && e["item"]["type"] == "agent_message"
        && e["item"]["text"].as_str().unwrap().contains("json hi")));
}

#[test]
fn run_mock_demo_is_honest_when_denied_and_writes_when_yolo() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("data");
    let data_s = data.display().to_string();
    let cfg = isolate(ws.path());
    // Headless plan mode blocks writes honestly.
    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock-demo",
            "--mode",
            "plan",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "demo",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("could not finish because a tool call was denied"),
        "{out}"
    );
    assert!(
        !ws.path().join("ris-demo/hello.txt").exists(),
        "denied write must not create the file"
    );

    // --yolo bypasses approvals and the demo completes.
    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock-demo",
            "--yolo",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "demo",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Demo complete"), "{out}");
    assert!(err.contains("[tool] ok write"), "{err}");
    assert_eq!(
        std::fs::read_to_string(ws.path().join("ris-demo/hello.txt"))
            .unwrap()
            .trim(),
        "Hello from Ris — your agent runtime is alive."
    );
}

#[test]
fn sessions_list_show_export_delete_use_prefixes() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("data");
    let data_s = data.display().to_string();
    let cfg = isolate(ws.path());
    let (code, _, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "remember this session",
        ],
    );
    assert_eq!(code, 0, "{err}");

    let sessions_dir = data.join("sessions");
    let id = std::fs::read_dir(&sessions_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .to_string_lossy()
        .to_string();
    let short = &id[5..13];

    let (code, out, _) = run(
        ws.path(),
        &["sessions", "list", "--data-dir", &data_s, "--config", &cfg],
    );
    assert_eq!(code, 0);
    assert!(out.contains(&id), "{out}");
    assert!(out.contains("mock/mock"), "{out}");

    let (code, out, _) = run(
        ws.path(),
        &[
            "sessions",
            "show",
            short,
            "--json",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["meta"]["id"], id);
    assert!(v["entries"].as_array().unwrap().len() >= 2);

    let (code, out, _) = run(
        ws.path(),
        &[
            "sessions",
            "show",
            short,
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0);
    assert!(out.contains("remember this session"), "{out}");

    let export_path = ws.path().join("export.md");
    let (code, out, _) = run(
        ws.path(),
        &[
            "sessions",
            "export",
            short,
            "--output",
            export_path.to_str().unwrap(),
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0, "{out}");
    let md = std::fs::read_to_string(&export_path).unwrap();
    assert!(md.contains("## You"));
    assert!(md.contains("remember this session"));
    assert!(md.contains("## Ris"));

    let (code, out, _) = run(
        ws.path(),
        &[
            "sessions",
            "delete",
            short,
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0, "{out}");
    assert!(!sessions_dir.join(&id).exists());
    let (code, _, err) = run(
        ws.path(),
        &[
            "sessions",
            "show",
            short,
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("no session matches"), "{err}");
}

#[test]
fn mcp_test_uses_configured_stdio_server() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("data");
    let data_s = data.display().to_string();
    let exe = env!("CARGO_BIN_EXE_ris").replace('\\', "/");
    std::fs::create_dir_all(ws.path().join(".ris")).unwrap();
    std::fs::write(
        ws.path().join(".ris/config.toml"),
        format!("[mcp.servers.mock]\ncommand = \"{exe}\"\nargs = [\"debug-mcp-server\"]\n"),
    )
    .unwrap();
    // Untrusted project stdio MCP server must NOT auto-spawn.
    let (code, out, _err) = run(
        ws.path(),
        &["mcp", "list", "-m", "mock/mock", "--data-dir", &data_s],
    );
    assert_eq!(code, 0);
    assert!(
        !out.contains("mock") || out.contains("No MCP servers configured"),
        "untrusted project stdio MCP should be disabled: {out}"
    );

    // Explicitly trusting the project enables its stdio MCP server.
    let (code, out, err) = run(
        ws.path(),
        &[
            "mcp",
            "test",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--trust-project",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("ris-mcp-mock"), "{out}");
    assert!(out.contains("mcp__mock__echo"), "{out}");
    assert!(out.contains("mcp__mock__add"), "{out}");
    assert!(out.contains("2 tools"), "{out}");

    // Subsequent run remembers trust without needing --trust-project again.
    let (code, out, _) = run(
        ws.path(),
        &["mcp", "list", "-m", "mock/mock", "--data-dir", &data_s],
    );
    assert_eq!(code, 0);
    assert!(out.contains("mock") && out.contains("stdio"), "{out}");

    // Modifying .ris/config.toml invalidates trust.
    std::fs::write(
        ws.path().join(".ris/config.toml"),
        format!(
            "# changed\n[mcp.servers.mock]\ncommand = \"{exe}\"\nargs = [\"debug-mcp-server\"]\n"
        ),
    )
    .unwrap();
    let (code, out, _) = run(
        ws.path(),
        &["mcp", "list", "-m", "mock/mock", "--data-dir", &data_s],
    );
    assert_eq!(code, 0);
    assert!(
        out.contains("No MCP servers configured"),
        "modified project config must invalidate trust: {out}"
    );
}

#[test]
fn init_doctor_skills_and_serve_guard() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("data");
    let data_s = data.display().to_string();

    let (code, out, err) = run(ws.path(), &["init"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("created"));
    assert!(ws.path().join(".ris/config.toml").is_file());
    assert!(ws.path().join("AGENTS.md").is_file());
    let (code, out, _) = run(ws.path(), &["init"]);
    assert_eq!(code, 0);
    assert!(out.contains("exists"));

    let (code, out, err) = run(
        ws.path(),
        &["doctor", "-m", "mock/mock", "--data-dir", &data_s],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Ris doctor"), "{out}");
    assert!(out.contains("sandbox: backend="), "{out}");
    assert!(
        out.contains("providers ready:") && out.contains("mock"),
        "{out}"
    );

    // Skills discovery and argument expansion.
    let skill_dir = ws.path().join(".ris/skills/deploy");
    std::fs::create_dir_all(skill_dir.join("scripts")).unwrap();
    std::fs::write(skill_dir.join("scripts/run.sh"), "echo hi").unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: deploy\ndescription: Deploy the service\n---\nDeploy to $1 in $env with $ARGUMENTS.\n",
    )
    .unwrap();
    let (code, out, err) = run(
        ws.path(),
        &["skills", "list", "-m", "mock/mock", "--data-dir", &data_s],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("deploy"), "{out}");
    assert!(out.contains("project"), "{out}");
    assert!(out.contains("SKILL.md"), "{out}");
    let (code, out, err) = run(
        ws.path(),
        &[
            "skills",
            "show",
            "deploy",
            "--args",
            "prod env=eu-west",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("Deploy to prod in eu-west with prod env=eu-west."),
        "{out}"
    );
    assert!(out.contains("scripts/run.sh"), "{out}");
    let (code, _, err) = run(
        ws.path(),
        &[
            "skills",
            "show",
            "missing",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("unknown skill"), "{err}");

    // Refuses to bind a public interface without a token.
    let (code, _, err) = run(
        ws.path(),
        &[
            "serve",
            "--bind",
            "0.0.0.0:0",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("refusing to bind"), "{err}");
}

#[test]
fn env_overrides_config_provider_model_and_mode() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join(".ris")).unwrap();
    std::fs::write(
        ws.path().join(".ris/config.toml"),
        "[model]\nprovider = \"anthropic\"\nname = \"claude-opus-5-5\"\n\n[permissions]\nmode = \"default\"\n",
    )
    .unwrap();
    let data = ws.path().join("data");
    let out = Command::new(env!("CARGO_BIN_EXE_ris"))
        .args([
            "run",
            "--cwd",
            ws.path().to_str().unwrap(),
            "--data-dir",
            data.to_str().unwrap(),
            "demo",
        ])
        .current_dir(ws.path())
        .env("RIS_HOME", ws.path().join("home"))
        .env("RIS_PROVIDER", "mock")
        .env("RIS_MODEL", "mock-demo")
        .env("RIS_MODE", "yolo")
        .output()
        .expect("failed to run ris");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(code, 0, "stderr: {stderr}\nstdout: {stdout}");
    assert!(stdout.contains("Demo complete"), "stdout: {stdout}");
    assert!(
        ws.path().join("ris-demo/hello.txt").is_file(),
        "env RIS_MODE=yolo should override the config file mode"
    );
}

fn parse_jsonl(out: &str) -> Vec<Value> {
    let mut values = Vec::new();
    for (idx, line) in out.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(v) => values.push(v),
            Err(e) => panic!("invalid JSONL at line {}: {e}: {line}", idx + 1),
        }
    }
    values
}

fn json_session_id(out: &str) -> String {
    for v in parse_jsonl(out) {
        if let Some(sid) = v.get("session_id").and_then(|s| s.as_str()) {
            return sid.to_string();
        }
    }
    panic!("no session_id in JSONL output: {out}");
}

#[test]
fn run_resume_and_continue_reuse_existing_session() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("data");
    let data_s = data.display().to_string();
    let cfg = isolate(ws.path());

    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--json",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "remember alpha",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let sid = json_session_id(&out);

    // Resume by unique id prefix.
    let prefix = &sid[..12.min(sid.len())];
    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--json",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "--resume",
            prefix,
            "second turn",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(json_session_id(&out), sid, "resume must reuse the session");

    // -c continues the latest session.
    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--json",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "-c",
            "third turn",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(
        json_session_id(&out),
        sid,
        "-c must reuse the latest session"
    );

    let (code, out, err) = run(
        ws.path(),
        &[
            "sessions",
            "list",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.lines()
            .filter(|l| l.trim_start().starts_with("sess_"))
            .count(),
        1,
        "resumed runs must not create new sessions: {out}"
    );

    let (code, out, _) = run(
        ws.path(),
        &[
            "sessions",
            "show",
            &sid,
            "--json",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0);
    let v: Value = serde_json::from_str(&out).unwrap();
    let entries = v["entries"].as_array().unwrap();
    assert!(
        entries.len() >= 6,
        "expected three turns of entries: {entries:?}"
    );

    // Missing resume target is an explicit error, not a silent new session.
    let (code, _, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "--resume",
            "sess_does_not_exist",
            "hello",
        ],
    );
    assert_eq!(code, 1);
    assert!(err.contains("no session matches"), "{err}");
}

#[test]
fn audit_verify_and_list_detect_tampering() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("data");
    let data_s = data.display().to_string();
    let cfg = isolate(ws.path());
    let (code, _, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock-demo",
            "--yolo",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "demo",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");

    let (code, out, err) = run(
        ws.path(),
        &[
            "audit",
            "verify",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("audit chain OK"), "{out}");

    let (code, out, err) = run(
        ws.path(),
        &[
            "audit",
            "list",
            "--json",
            "--limit",
            "100",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0, "{err}");
    let entries: Vec<Value> = serde_json::from_str(&out).unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.get("action").and_then(|a| a.as_str()) == Some("tool_call")),
        "expected tool_call audit entries: {out}"
    );

    // Tamper with the audit log: verification must fail.
    let log_path = data.join("audit").join("audit.log");
    let text = std::fs::read_to_string(&log_path).unwrap();
    let tampered = text.replacen("tool_call", "tool_calX", 1);
    assert_ne!(text, tampered);
    std::fs::write(&log_path, tampered).unwrap();
    let (code, _, err) = run(
        ws.path(),
        &[
            "audit",
            "verify",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 1, "tampered audit log must fail verification");
    assert!(err.contains("verification failed"), "{err}");
}

#[test]
fn m5_final_json_schema_rename_search_and_serve_ready_json() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let data_s = data.display().to_string();
    let cfg = ws.path().join("none.toml").display().to_string();

    // 1. `--final-json` emits a single structured JSON summary object on stdout.
    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "--final-json",
            "--preset",
            "minimal",
            "hello world",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let summary: Value = serde_json::from_str(&out).expect("valid final-json");
    assert_eq!(summary["status"], "completed");
    let sid = summary["session_id"].as_str().unwrap().to_string();

    // 2. `--output-schema` rejects non-conforming output with non-zero exit code.
    let (code, out_bad, _) = run(
        ws.path(),
        &[
            "run",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "--final-json",
            "--output-schema",
            r#"{"type":"object","required":["answer"]}"#,
            "echo plain text",
        ],
    );
    assert_ne!(code, 0, "schema validation failure must not exit 0");
    let bad_summary: Value = serde_json::from_str(&out_bad).expect("valid final-json on failure");
    assert_eq!(bad_summary["status"], "failed");
    assert!(
        bad_summary["error"]
            .as_str()
            .unwrap_or("")
            .contains("output schema validation failed")
    );

    // 3. `sessions rename` and `sessions search`.
    let (code, out, err) = run(
        ws.path(),
        &[
            "sessions",
            "rename",
            &sid,
            "Quarterly Sales Analysis",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Quarterly Sales Analysis"), "{out}");

    let (code, out, err) = run(
        ws.path(),
        &[
            "sessions",
            "search",
            "Quarterly",
            "-m",
            "mock/mock",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Quarterly Sales Analysis"), "{out}");

    // 4. `serve --bind 127.0.0.1:0 --ready-json --exit-on-stdin-eof` prints
    // single-line ready JSON with ephemeral port and exits cleanly on stdin EOF.
    let mut child = Command::new(env!("CARGO_BIN_EXE_ris"))
        .current_dir(ws.path())
        .args([
            "serve",
            "-m",
            "mock/mock",
            "--bind",
            "127.0.0.1:0",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "--preset",
            "office",
            "--ready-json",
            "--exit-on-stdin-eof",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
    let ready: Value = serde_json::from_str(line.trim()).expect("valid ready JSON line");
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["preset"], "office");
    assert!(
        ready["url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );

    // Close stdin -> server exits cleanly with code 0.
    drop(child.stdin.take());
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "serve must exit cleanly on stdin EOF: {status}"
    );
}

#[test]
fn login_and_logout_configure_providers_and_auth_store() {
    use std::io::Write;
    let ws = tempfile::tempdir().unwrap();
    let cfg_dir = ws.path().join("cfg");
    let cfg_path = cfg_dir.join("config.toml");
    let cfg_s = cfg_path.display().to_string();
    let auth_path = cfg_dir.join("auth.json");

    // 1. Non-interactive login reads only the key.
    let mut child = Command::new(env!("CARGO_BIN_EXE_ris"))
        .current_dir(ws.path())
        .env("RIS_HOME", ws.path().join("home"))
        .args([
            "auth",
            "login",
            "deepseek",
            "--api-key-stdin",
            "--config",
            &cfg_s,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "sk-deepseek-test-123456").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Saved provider `deepseek`"), "{stdout}");
    assert!(stdout.contains("sk-d…3456"), "{stdout}");
    assert!(
        !stdout.contains("sk-deepseek-test-123456"),
        "secret must be masked"
    );
    assert!(cfg_path.is_file());
    assert!(auth_path.is_file());
    let cfg_text = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(cfg_text.contains("provider = \"deepseek\""), "{cfg_text}");
    assert!(
        !cfg_text.contains("sk-deepseek-test-123456"),
        "key must not be written to config.toml"
    );

    // 2. Non-interactive `ris auth login` for Google Gemini and custom Other provider (Anthropic format).
    let (code, out, err) = run(
        ws.path(),
        &[
            "auth",
            "login",
            "gemini",
            "--config",
            &cfg_s,
            "--api-key",
            "AIzaTestGeminiKey123456",
            "--model",
            "gemini-2.5-flash",
            "--no-default",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Saved provider `gemini`"), "{out}");

    let (code, out, err) = run(
        ws.path(),
        &[
            "auth",
            "login",
            "my-claude-proxy",
            "--config",
            &cfg_s,
            "--format",
            "anthropic",
            "--base-url",
            "https://proxy.example.com",
            "--api-key",
            "sk-ant-proxy-999999",
            "--model",
            "claude-sonnet-5-5",
            "--no-default",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Saved provider `my-claude-proxy`"), "{out}");
    assert!(out.contains("format:   anthropic"), "{out}");

    // 3. `ris auth status` shows configured providers and auth.json status.
    let (code, out, err) = run(ws.path(), &["auth", "status", "--config", &cfg_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Default: deepseek/deepseek-flash"), "{out}");
    assert!(out.contains("gemini"), "{out}");
    assert!(out.contains("my-claude-proxy"), "{out}");

    // 4. `ris auth logout gemini` removes stored credential from auth.json.
    let (code, out, err) = run(ws.path(), &["auth", "logout", "gemini", "--config", &cfg_s]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("Removed stored API key for `gemini`"), "{out}");
}

#[test]
fn auth_is_user_scoped_and_rotation_preserves_defaults() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    std::fs::create_dir(ws.join(".ris")).unwrap();
    std::fs::write(
        ws.join(".ris/config.toml"),
        r#"
[providers.openai]
base_url = "https://example.invalid/v1"
api_key_env = "PROJECT_TOKEN"
"#,
    )
    .unwrap();
    let cfg = ws.join("user.toml");
    std::fs::write(&cfg, "# keep this comment\n").unwrap();
    let invoke = |args: &[&str]| {
        let mut options = vec!["--config", cfg.to_str().unwrap()];
        options.extend(args);
        run(ws, &options)
    };
    let (code, _, err) = invoke(&["auth", "login", "openai", "--api-key", "test-login-value"]);
    assert_eq!(code, 0, "{err}");
    let original = std::fs::read_to_string(&cfg).unwrap();
    assert!(original.contains("# keep this comment"));
    assert!(!original.contains("providers"));
    assert!(!original.contains("example.invalid"));
    let auth = ws.join("auth.json");
    let stored = std::fs::read_to_string(&auth).unwrap();
    assert!(stored.contains("https://api.openai.com/v1"));
    assert_ne!(invoke(&["auth", "logout"]).0, 0);
    assert_ne!(invoke(&["auth", "login", "openai", "--api-key-stdin"]).0, 0);
    assert_eq!(stored, std::fs::read_to_string(&auth).unwrap());
    assert_eq!(
        invoke(&["auth", "login", "google", "--api-key", "new-fake-key"]).0,
        0
    );
    assert_eq!(original, std::fs::read_to_string(&cfg).unwrap());
    let (code, status, err) = invoke(&["auth", "status", "gemini", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert!(!status.contains("new-fake-key"));
    assert_eq!(
        serde_json::from_str::<Value>(&status).unwrap()[0]["stored"],
        true
    );
    let (_, out, _) = invoke(&["models", "default", "openai/org/example"]);
    assert_eq!(out.trim(), "openai/org/example");
    assert_eq!(invoke(&["models", "default"]).1, out);
    let (code, out, err) = invoke(&["models", "gemini", "--json"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["providers"][0]["default_model"],
        "gemini-4-neon"
    );
    let (code, out, err) = invoke(&["run", "-m", "mock/mock", "--quiet", "hello"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("hello"));
}

#[test]
fn custom_login_requires_an_explicit_destination_and_model() {
    let tmp = tempfile::tempdir().unwrap();
    let make = |extra: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ris"));
        cmd.current_dir(tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("other"))
            .args(["--config", "settings.toml", "auth", "login", "internal"])
            .args(extra)
            .output()
            .unwrap()
    };
    assert!(!make(&["--api-key", "fake"]).status.success());
    assert!(
        !make(&["--base-url", "https://localhost.invalid", "--model", "test"])
            .status
            .success()
    );
    assert!(!tmp.path().join("auth.json").exists());
    let out = make(&["--base-url", "http://[::1]:11434/v1", "--model", "test"]);
    assert!(out.status.success(), "{:?}", out.stderr);
    assert!(!tmp.path().join("auth.json").exists());
    assert!(make(&["--api-key", "dummy-rotate"]).status.success());
    assert!(tmp.path().join("auth.json").exists());
    assert!(!tmp.path().join("other/ris/auth.json").exists());
}

#[test]
fn environment_keys_override_saved_keys_but_are_not_persisted() {
    let tmp = tempfile::tempdir().unwrap();
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ris"))
            .current_dir(tmp.path())
            .env("OPENAI_API_KEY", "environment-only")
            .args(["--config", "local.toml", "auth"])
            .args(args)
            .output()
            .unwrap()
    };
    assert!(
        invoke(&["login", "openai", "--api-key", "stored-only"])
            .status
            .success()
    );
    let out = invoke(&["status", "openai", "--json"]);
    assert!(out.status.success());
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json[0]["source"], "env:OPENAI_API_KEY");
    assert!(
        !std::fs::read_to_string(tmp.path().join("auth.json"))
            .unwrap()
            .contains("environment-only")
    );
    assert!(invoke(&["logout", "openai"]).status.success());
    let out = invoke(&["status", "openai", "--json"]);
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json[0]["stored"], false);
    assert_eq!(json[0]["status"], "configured");
}

#[test]
fn retired_cli_forms_are_rejected_before_loading_configuration() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &["login"][..],
        &["login", "--list"],
        &["auth", "login", "--list"],
        &["logout"],
        &["--provider", "openai", "--model", "gpt-5"],
        &["run", "--provider", "mock", "demo"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_ris"))
            .current_dir(tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2), "{args:?}");
    }
    assert!(!tmp.path().join("ris").exists());
}

#[test]
fn help_scopes_flags_and_does_not_print_tokens_or_create_state() {
    let tmp = tempfile::tempdir().unwrap();
    let help = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_ris"))
            .current_dir(tmp.path())
            .env("RIS_HOME", tmp.path().join("state"))
            .env("XDG_CONFIG_HOME", tmp.path())
            .env("RIS_TOKEN", "private-help-sentinel")
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success() && result.stderr.is_empty(),
            "{args:?}"
        );
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(!text.contains("private-help-sentinel") && !text.contains('\x1b'));
        text
    };
    for cmd in ["run", "attach"] {
        assert!(help(&[cmd, "--help"]).contains("RIS_TOKEN"));
        assert!(help(&[cmd, "-h"]).contains("--token"));
    }
    let status = help(&["auth", "status", "--help"]);
    assert!(status.contains("--config") && status.contains("--json"));
    for arg in ["--yolo", "--api-key", "--resume", "--sandbox"] {
        assert!(!status.contains(arg));
    }
    let login = help(&["auth", "login", "--help"]);
    assert_eq!(login, help(&["help", "auth", "login"]));
    for arg in ["--api-key-stdin", "--base-url", "--model"] {
        assert!(login.contains(arg));
    }
    assert!(std::fs::read_dir(tmp.path()).unwrap().next().is_none());
}

#[test]
fn print_shortcut_output_file_goal_and_trust_subcommand() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let out_file = ws.path().join("answer.txt");

    // `ris -p` headless shortcut works cleanly.
    let p_out = Command::new(env!("CARGO_BIN_EXE_ris"))
        .current_dir(ws.path())
        .env("XDG_CONFIG_HOME", ws.path().join("xdg"))
        .args([
            "-m",
            "mock/mock",
            "--data-dir",
            data.to_str().unwrap(),
            "-p",
            "Hello from -p",
        ])
        .output()
        .unwrap();
    assert!(
        p_out.status.success(),
        "ris -p failed: {}",
        String::from_utf8_lossy(&p_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&p_out.stdout).contains("Hello from -p"),
        "{}",
        String::from_utf8_lossy(&p_out.stdout)
    );

    // `ris run --output-file` writes final response atomically.
    let run_out = Command::new(env!("CARGO_BIN_EXE_ris"))
        .current_dir(ws.path())
        .env("XDG_CONFIG_HOME", ws.path().join("xdg"))
        .args([
            "run",
            "-m",
            "mock/mock",
            "--data-dir",
            data.to_str().unwrap(),
            "--quiet",
            "--output-file",
            out_file.to_str().unwrap(),
            "Saved reply",
        ])
        .output()
        .unwrap();
    assert!(run_out.status.success());
    assert!(
        std::fs::read_to_string(&out_file)
            .unwrap()
            .contains("Saved reply")
    );

    // `ris init` + `ris trust` + `ris trust --revoke`.
    let init = Command::new(env!("CARGO_BIN_EXE_ris"))
        .current_dir(ws.path())
        .args(["init"])
        .output()
        .unwrap();
    assert!(init.status.success());

    let trust = Command::new(env!("CARGO_BIN_EXE_ris"))
        .current_dir(ws.path())
        .args(["trust", "--data-dir", data.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        trust.status.success(),
        "trust failed: {}",
        String::from_utf8_lossy(&trust.stderr)
    );
    assert!(String::from_utf8_lossy(&trust.stdout).contains("Trusted"));

    let revoke = Command::new(env!("CARGO_BIN_EXE_ris"))
        .current_dir(ws.path())
        .args(["trust", "--revoke", "--data-dir", data.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(revoke.status.success());
    assert!(String::from_utf8_lossy(&revoke.stdout).contains("Revoked"));
}

#[test]
fn ris_acp_stdio_initialize_and_prompt() {
    use std::io::Write;
    use std::process::Stdio;

    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join("data");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ris"))
        .current_dir(ws.path())
        .env("XDG_CONFIG_HOME", ws.path().join("xdg"))
        .args([
            "acp",
            "-m",
            "mock/mock",
            "--no-mcp",
            "--data-dir",
            data.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":2}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"session/new","params":{{}}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "ris acp failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let init = frames
        .iter()
        .find(|f| f["id"] == 1)
        .expect("missing initialize response");
    assert_eq!(init["result"]["protocolVersion"], 1);
    assert_eq!(init["result"]["agentInfo"]["name"], "ris");
    let created = frames
        .iter()
        .find(|f| f["id"] == 2)
        .expect("missing session/new response");
    assert!(created["result"]["sessionId"].as_str().is_some());
    assert!(created["result"]["configOptions"].is_array());
}
