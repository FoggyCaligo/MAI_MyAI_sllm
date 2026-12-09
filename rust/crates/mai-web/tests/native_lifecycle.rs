use mai_web::lifecycle::{
    client::Client,
    manager::{self, Rebuilder},
    protocol::Stage,
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;
struct Build {
    calls: AtomicUsize,
    fail: bool,
}
impl Rebuilder for Build {
    fn rebuild<'a>(
        &'a self,
        _root: &'a Path,
        _stage: &'a Stage,
    ) -> mai_runtime::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err("controlled build failure".into())
            } else {
                Ok(())
            }
        })
    }
}
fn root() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    std::fs::create_dir(d.path().join("rust")).unwrap();
    std::fs::write(d.path().join("rust/.env"),format!("OWNER_USERS='[{{\"user_id\":\"fixture\",\"user_pw\":\"test-only\",\"db_id\":\"stable\"}}]'\nTRIAL_USERS=[]\nMAI_RUST_MODEL=fixture\nLLAMACPP_HOST=http://127.0.0.1:9\nMAI_RUST_LLAMA_MODE=direct\nMAI_RUST_PORT={port}\nREMOTE_HOSTING_PROVIDER=none\nVOICE_STT_PROVIDER=web_speech\nMAI_RUST_ENABLE_TERMINAL=0\n")).unwrap();
    d
}
fn stage() -> Stage {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_mai-web"));
    Stage {
        version: 1,
        source_bin: bin.parent().unwrap().to_path_buf(),
        target_dir: bin.parent().unwrap().parent().unwrap().to_path_buf(),
        target: None,
        release: false,
    }
}
async fn client(root: &Path) -> Client {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(c) = manager::load_connection(root).and_then(Client::new) {
                if c.status().await.is_ok_and(|v| v["phase"] == "running") {
                    return c;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("native manager did not become ready")
}
#[tokio::test]
async fn restart_requires_handoff_and_confirms_only_after_new_native_health() {
    let d = root();
    let root = d.path().to_path_buf();
    let token = CancellationToken::new();
    let build = Arc::new(Build {
        calls: AtomicUsize::new(0),
        fail: false,
    });
    let r = root.clone();
    let t = token.clone();
    let b = build.clone();
    let manager = tokio::spawn(async move {
        manager::supervise_with_builder(&r, stage(), true, t, false, b).await
    });
    let c = client(&root).await;
    let before = c.status().await.unwrap()["instance"].clone();
    let run = uuid::Uuid::new_v4().to_string();
    let receipt = c.prepare(&run, false).await.unwrap();
    assert!(!receipt.result_confirmed);
    assert_eq!(build.calls.load(Ordering::SeqCst), 0);
    assert_eq!(c.status().await.unwrap()["instance"], before);
    let duplicate = c.prepare(&run, false).await.unwrap();
    assert_eq!(duplicate.request_id, receipt.request_id);
    assert!(c
        .prepare(&uuid::Uuid::new_v4().to_string(), false)
        .await
        .is_err());
    c.handoff(&run, &receipt, true).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(15), manager)
        .await
        .unwrap()
        .unwrap()
        .unwrap());
    assert_eq!(build.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        manager::read_record(&root, &receipt.request_id).unwrap()["status"],
        "awaiting_launch"
    );
    let r = root.clone();
    let t = token.clone();
    let b = build.clone();
    let next = tokio::spawn(async move {
        manager::supervise_with_builder(&r, stage(), true, t, true, b).await
    });
    let c = client(&root).await;
    assert_ne!(c.status().await.unwrap()["instance"], before);
    let result = manager::read_record(&root, &receipt.request_id).unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["result_confirmed"], true);
    c.stop().await.unwrap();
    assert!(!tokio::time::timeout(Duration::from_secs(15), next)
        .await
        .unwrap()
        .unwrap()
        .unwrap());
    assert!(!root.join("MAI_MEMORY/rust-manager.json").exists());
}
#[tokio::test]
async fn cancelled_turn_and_build_failure_do_not_become_success_or_replay() {
    let d = root();
    let root = d.path().to_path_buf();
    let token = CancellationToken::new();
    let build = Arc::new(Build {
        calls: AtomicUsize::new(0),
        fail: true,
    });
    let r = root.clone();
    let b = build.clone();
    let task = tokio::spawn(async move {
        manager::supervise_with_builder(&r, stage(), true, token, false, b).await
    });
    let c = client(&root).await;
    let run = uuid::Uuid::new_v4().to_string();
    let ticket = c.prepare(&run, false).await.unwrap();
    c.cancel_run(&run).await.unwrap();
    assert!(c.handoff(&run, &ticket, true).await.is_err());
    assert_eq!(build.calls.load(Ordering::SeqCst), 0);
    let run = uuid::Uuid::new_v4().to_string();
    let ticket = c.prepare(&run, false).await.unwrap();
    c.handoff(&run, &ticket, true).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .unwrap()
        .unwrap()
        .is_err());
    let result = manager::read_record(&root, &ticket.request_id).unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(result["result_confirmed"], false);
    assert!(!root.join("MAI_MEMORY/rust-restart.pending").exists());
}
#[tokio::test]
async fn manager_control_requires_secret_and_correct_instance() {
    let d = root();
    let root = d.path().to_path_buf();
    let token = CancellationToken::new();
    let build = Arc::new(Build {
        calls: AtomicUsize::new(0),
        fail: false,
    });
    let r = root.clone();
    let t = token.clone();
    let task = tokio::spawn(async move {
        manager::supervise_with_builder(&r, stage(), true, t, false, build).await
    });
    let c = client(&root).await;
    let connection = manager::load_connection(&root).unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let code = http
        .post(format!("{}status", connection.url))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(code, 401);
    let status = c.status().await.unwrap();
    let forged = json!({"instance":"wrong","pid":status["pid"],"port":8000});
    assert_eq!(
        http.post(format!("{}ready", connection.url))
            .bearer_auth(&connection.secret)
            .json(&forged)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    c.stop().await.unwrap();
    assert!(!task.await.unwrap().unwrap());
}
