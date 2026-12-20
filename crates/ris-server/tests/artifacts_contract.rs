//! M3 Web File Artifact contract tests:
//! - 20 MiB upload, immutable snapshot, SHA-256 digest & ETag
//! - Workspace Output publish (and path-traversal rejection)
//! - Process restart -> download by ID with exact digest & If-None-Match 304
//! - Cross-session isolation (Session B cannot read/download/delete Session A's artifacts)
//! - Quota enforcement & quota release on deletion

use ris_client::RisClient;
use ris_core::RuntimeBuilder;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_protocol::*;
use ris_provider::MockProvider;
use ris_server::{run_with_listener, server_state};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

struct ArtifactServer {
    rt: Arc<ris_core::AgentRuntime>,
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl ArtifactServer {
    async fn start(ws: &Path, data_dir: &Path, quota_bytes: u64) -> Self {
        let no_cfg = ws.join("none.toml");
        let cfg = RuntimeConfig::load(
            ws,
            &CliOverrides {
                provider: Some("mock".into()),
                model: Some("mock".into()),
                data_dir: Some(data_dir.display().to_string()),
                config_file: Some(no_cfg.display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let rt = RuntimeBuilder::new(cfg.clone())
            .provider(Arc::new(MockProvider::standard()))
            .artifact_quota_bytes(quota_bytes)
            .build()
            .await
            .unwrap();
        let state = server_state(rt.clone(), None, cfg.workspace.clone(), None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = run_with_listener(state, listener).await;
        });
        Self { rt, addr, task }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn client(&self) -> RisClient {
        RisClient::new(self.base_url(), None)
    }

    async fn crash(self) {
        self.task.abort();
        self.rt.shutdown().await;
    }
}

#[tokio::test]
async fn m3_twenty_mib_upload_publish_restart_download_isolation_and_quota() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let twenty_mib = 20 * 1024 * 1024usize;
    let quota = (22 * 1024 * 1024) as u64;

    let srv = ArtifactServer::start(ws.path(), &data, quota).await;
    let client = srv.client();

    let sess_a = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();
    let sess_b = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();
    let sid_a = sess_a.meta.id.clone();
    let sid_b = sess_b.meta.id.clone();

    // 1. Upload a 20 MiB deterministic payload as Input artifact.
    let mut big_data = vec![0u8; twenty_mib];
    for (i, byte) in big_data.iter_mut().enumerate() {
        *byte = ((i * 31 + 17) % 251) as u8;
    }
    let uploaded = client
        .upload_artifact(
            &sid_a,
            "sales-2026.xlsx",
            ArtifactKind::Input,
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            big_data.clone(),
        )
        .await
        .unwrap();
    assert_eq!(uploaded.kind, ArtifactKind::Input);
    assert_eq!(uploaded.size_bytes, twenty_mib as u64);
    assert_eq!(uploaded.etag, format!("\"{}\"", uploaded.sha256));

    // 2. Publish a generated Output artifact from the workspace.
    let report_bytes = b"Summary Report: Q4 revenue = $1,250,000\n".to_vec();
    std::fs::write(ws.path().join("report.txt"), &report_bytes).unwrap();
    let published = client
        .publish_artifact(
            &sid_a,
            &PublishArtifactRequest {
                path: "report.txt".into(),
                name: Some("q4-report.txt".into()),
                content_type: Some("text/plain".into()),
                source_turn_id: None,
                ttl_seconds: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(published.kind, ArtifactKind::Output);
    assert_eq!(published.name, "q4-report.txt");
    assert_eq!(published.size_bytes, report_bytes.len() as u64);

    // 3. Path traversal in publish_artifact is rejected (400 Bad Request).
    let traversal = client
        .publish_artifact(
            &sid_a,
            &PublishArtifactRequest {
                path: "../../etc/passwd".into(),
                name: None,
                content_type: None,
                source_turn_id: None,
                ttl_seconds: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            traversal,
            ris_client::ClientError::Status { status: 400, .. }
        ),
        "expected 400 on path traversal, got {traversal:?}"
    );

    // 4. Uploading another 5 MiB exceeds the 22 MiB quota -> 413 Payload Too Large.
    let over_quota = client
        .upload_artifact(
            &sid_a,
            "too-big.bin",
            ArtifactKind::Input,
            "application/octet-stream",
            vec![7u8; 5 * 1024 * 1024],
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            over_quota,
            ris_client::ClientError::Status { status: 413, .. }
        ),
        "expected 413 quota exceeded, got {over_quota:?}"
    );

    // 5. Simulate server crash & restart -> download both artifacts and verify digests & ETag 304.
    srv.crash().await;
    let srv2 = ArtifactServer::start(ws.path(), &data, quota).await;
    let client2 = srv2.client();
    let base2 = srv2.base_url();

    let downloaded_big = client2
        .download_artifact(&sid_a, &uploaded.id)
        .await
        .unwrap();
    assert_eq!(downloaded_big.len(), big_data.len());
    assert_eq!(downloaded_big, big_data);

    let downloaded_rep = client2
        .download_artifact(&sid_a, &published.id)
        .await
        .unwrap();
    assert_eq!(downloaded_rep, report_bytes);

    // Conditional GET with matching ETag returns 304 Not Modified.
    let http = reqwest::Client::new();
    let not_mod = http
        .get(format!(
            "{base2}/v1/sessions/{sid_a}/artifacts/{}/content",
            published.id
        ))
        .header("If-None-Match", &published.etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_mod.status().as_u16(), 304);

    // 6. Cross-session isolation: Session B cannot download or delete Session A's artifact.
    let cross_dl = client2.download_artifact(&sid_b, &published.id).await;
    assert!(
        matches!(cross_dl, Err(ris_client::ClientError::NotFound(_))),
        "cross-session download must be denied with 404, got {cross_dl:?}"
    );
    let cross_del = client2.delete_artifact(&sid_b, &published.id).await;
    assert!(matches!(
        cross_del,
        Err(ris_client::ClientError::NotFound(_))
    ));

    // 7. Deleting the 20 MiB artifact frees quota so a 5 MiB upload now succeeds!
    client2.delete_artifact(&sid_a, &uploaded.id).await.unwrap();
    let after_free = client2
        .upload_artifact(
            &sid_a,
            "fits-now.bin",
            ArtifactKind::Input,
            "application/octet-stream",
            vec![9u8; 5 * 1024 * 1024],
        )
        .await
        .unwrap();
    assert_eq!(after_free.size_bytes, 5 * 1024 * 1024);

    srv2.crash().await;
}
