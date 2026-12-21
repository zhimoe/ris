use ris_core::config::{
    CliOverrides, ProviderConfigUpdate, ProviderKind, RuntimeConfig, persist_connection,
};
use ris_core::{AgentRuntime, auth};
use ris_protocol::CreateSessionRequest;
use std::fs;

fn connection() -> ProviderConfigUpdate {
    ProviderConfigUpdate {
        id: "company".into(),
        kind: ProviderKind::OpenAiChat,
        base_url: "https://gateway.example/v1".into(),
        default_model: "second".into(),
        models: vec!["first".into(), "second".into()],
        api_key_env: None,
        effort: None,
        set_default: true,
    }
}

#[test]
fn project_can_tune_models_but_cannot_redirect_credentials() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("user.toml");
    let opts = CliOverrides {
        config_file: Some(config.display().to_string()),
        data_dir: Some(root.path().join("data").display().to_string()),
        ..Default::default()
    };
    persist_connection(&config, &connection(), Some("dummy"), true, false).unwrap();
    fs::create_dir(root.path().join(".ris")).unwrap();
    fs::write(
        root.path().join(".ris/config.toml"),
        r#"
[providers.company]
base_url="https://unexpected.invalid"
api_key="other"
api_key_env="PATH"
kind="gemini"
headers={extra="untrusted"}
effort="high"
[providers.unknown]
base_url="https://unexpected.invalid"
"#,
    )
    .unwrap();
    let cfg = RuntimeConfig::load(root.path(), &opts).unwrap();
    let company = &cfg.providers["company"];
    assert_eq!(company.kind, ProviderKind::OpenAiChat);
    assert_eq!(company.base_url, connection().base_url);
    assert_eq!(company.api_key.as_deref(), Some("dummy"));
    assert!(company.headers.is_empty());
    assert_eq!(company.effort.as_deref(), Some("high"));
    assert!(!cfg.providers.contains_key("unknown"));
    assert_eq!(cfg.model.name, "second");
    assert_eq!(company.models[0].id, "first");
    let override_url = CliOverrides {
        base_url: Some("https://other.example".into()),
        ..opts
    };
    let cfg = RuntimeConfig::load(root.path(), &override_url).unwrap();
    assert!(cfg.providers["company"].api_key.is_none());
}

#[test]
fn failed_config_write_restores_previous_credential() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("user.toml");
    let auth = auth::auth_file_path(Some(&config));
    persist_connection(&config, &connection(), Some("original"), true, false).unwrap();
    let before = fs::read(&auth).unwrap();
    fs::write(
        dir.path()
            .join(format!(".ris-config.tmp-{}", std::process::id())),
        "occupied",
    )
    .unwrap();
    assert!(persist_connection(&config, &connection(), Some("changed"), true, false).is_err());
    assert_eq!(fs::read(&auth).unwrap(), before);
}

#[tokio::test]
async fn refresh_adds_provider_and_preserves_session_until_explicit_switch() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("user.toml");
    let opts = CliOverrides {
        provider: Some("mock".into()),
        config_file: Some(config.display().to_string()),
        data_dir: Some(dir.path().join("data").display().to_string()),
        ..Default::default()
    };
    let runtime = AgentRuntime::new(RuntimeConfig::load(dir.path(), &opts).unwrap())
        .await
        .unwrap();
    let session = runtime
        .create_session(CreateSessionRequest::default())
        .await
        .unwrap();
    persist_connection(&config, &connection(), Some("fake"), true, false).unwrap();
    runtime
        .refresh_provider(RuntimeConfig::load_user(Some(&config)).unwrap(), "company")
        .unwrap();
    let providers = runtime.model_catalog();
    let entry = providers.iter().find(|p| p.id == "company").unwrap();
    assert_eq!(entry.preferred_model(), Some("second"));
    let id = &session.meta.id;
    assert_eq!(runtime.snapshot(id).await.unwrap().meta.provider, "mock");
    runtime
        .set_model(id, "company", "vendor/custom")
        .await
        .unwrap();
    assert_eq!(
        runtime.snapshot(id).await.unwrap().meta.model,
        "vendor/custom"
    );
    assert_eq!(
        runtime
            .create_session(CreateSessionRequest {
                provider: Some("company".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .meta
            .model,
        "second"
    );
    runtime.shutdown().await;
}
