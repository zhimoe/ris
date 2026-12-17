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
            "--provider",
            "mock",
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
            "--provider",
            "mock",
            "--json",
            "--data-dir",
            &data_s,
            "--config",
            &cfg,
            "json hi",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let events: Vec<Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).expect("each line is JSON"))
        .collect();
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
    // Headless default mode denies approvals.
    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "--provider",
            "mock",
            "--model",
            "mock-demo",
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
    assert!(err.contains("[approval]"), "{err}");
    assert!(
        !ws.path().join("ris-demo/hello.txt").exists(),
        "denied write must not create the file"
    );

    // --yolo bypasses approvals and the demo completes.
    let (code, out, err) = run(
        ws.path(),
        &[
            "run",
            "--provider",
            "mock",
            "--model",
            "mock-demo",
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
            "--provider",
            "mock",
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
    let (code, out, err) = run(
        ws.path(),
        &["mcp", "test", "--provider", "mock", "--data-dir", &data_s],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert!(out.contains("ris-mcp-mock"), "{out}");
    assert!(out.contains("mcp__mock__echo"), "{out}");
    assert!(out.contains("mcp__mock__add"), "{out}");
    assert!(out.contains("2 tools"), "{out}");

    let (code, out, _) = run(
        ws.path(),
        &["mcp", "list", "--provider", "mock", "--data-dir", &data_s],
    );
    assert_eq!(code, 0);
    assert!(out.contains("mock") && out.contains("stdio"), "{out}");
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
        &["doctor", "--provider", "mock", "--data-dir", &data_s],
    );
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("Ris doctor"), "{out}");
    assert!(out.contains("sandbox: backend="), "{out}");
    assert!(out.contains("providers ready: mock"), "{out}");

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
        &[
            "skills",
            "list",
            "--provider",
            "mock",
            "--data-dir",
            &data_s,
        ],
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
            "--provider",
            "mock",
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
            "--provider",
            "mock",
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
            "--provider",
            "mock",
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
