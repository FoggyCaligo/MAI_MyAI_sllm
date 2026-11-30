//! Real native server/child process lifecycle, with a test-only HTTP upstream.
//! The synthetic GGUF header is not a language model or an inference test.
#![cfg(unix)]
use std::{
    net::TcpListener,
    process::{Child, Command, Stdio},
    time::Duration,
};
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn pair() -> u16 {
    for _ in 0..100 {
        let first = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = first.local_addr().unwrap().port();
        if port < 65535 && TcpListener::bind(("127.0.0.1", port + 1)).is_ok() {
            return port;
        }
    }
    panic!("free neighboring ports unavailable")
}
#[tokio::test]
async fn sigterm_shuts_down_native_web_gateway_and_owned_model_process() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let probe = root.join("router-probe");
    assert!(Command::new("rustc")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/router_probe.rs"
        ))
        .args(["-o"])
        .arg(&probe)
        .status()
        .unwrap()
        .success());
    std::fs::create_dir_all(root.join("models/synthetic")).unwrap();
    let gguf = root.join("models/synthetic/header-only.gguf");
    std::fs::write(&gguf, b"GGUF-test-only").unwrap();
    let model_port = pair();
    let web_port = loop {
        let p = pair();
        if p != model_port && p != model_port + 1 && p + 1 != model_port {
            break p;
        }
    };
    let logs = root.join("server.log");
    let out = std::fs::File::create(&logs).unwrap();
    let mut process = Process(
        Command::new(env!("CARGO_BIN_EXE_mai-web"))
            .arg("--root")
            .arg(root)
            .arg("--manage-llama")
            .env(
                "OWNER_USERS",
                r#"[{"user_id":"synthetic","user_pw":"test-only","db_id":"stable"}]"#,
            )
            .env("TRIAL_USERS", "[]")
            .env("LLM_BACKEND", "llamacpp")
            .env("MAI_PORT", web_port.to_string())
            .env("MAI_RUST_PORT", web_port.to_string())
            .env("MAI_RUST_LLAMA_MODE", "router")
            .env("LLAMACPP_HOST", format!("http://127.0.0.1:{model_port}"))
            .env("MAI_RUST_LLAMA_SERVER", probe)
            .env("LLAMACPP_MAIN_GGUF_PATH", &gguf)
            .env("LLAMACPP_GGUF_DIRECTORY", root.join("models"))
            .env("MAI_MIN_AVAILABLE_RAM_MIB", "1")
            .env("REMOTE_HOSTING_PROVIDER", "none")
            .env("VOICE_STT_PROVIDER", "web_speech")
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap(),
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let url = format!("http://127.0.0.1:{web_port}/health");
    let ready = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if client
                .get(&url)
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return;
            }
            assert!(
                process.0.try_wait().unwrap().is_none(),
                "{}",
                std::fs::read_to_string(&logs).unwrap()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(ready.is_ok(), "{}", std::fs::read_to_string(&logs).unwrap());
    let catalog: serde_json::Value = client
        .get(format!("http://127.0.0.1:{}/models", model_port + 1))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(catalog["pid"].as_u64().is_some());
    assert_eq!(
        unsafe { libc::kill(process.0.id() as i32, libc::SIGTERM) },
        0
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(exit) = process.0.try_wait().unwrap() {
                assert!(
                    exit.success(),
                    "{}",
                    std::fs::read_to_string(&logs).unwrap()
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    for port in [web_port, model_port, model_port + 1] {
        assert!(
            TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "port {port} remained occupied"
        );
    }
}
