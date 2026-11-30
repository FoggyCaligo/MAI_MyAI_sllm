//! Real native server/child process lifecycle, with a test-only HTTP upstream.
//! The synthetic GGUF header is not a language model or an inference test.
#![cfg(any(unix, windows))]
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
async fn separate_ports_cannot_recover_or_mutate_another_live_servers_data() {
    let dir = tempfile::tempdir().unwrap();
    let make = |port: u16| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mai-web"));
        c.arg("--root")
            .arg(dir.path())
            .env(
                "OWNER_USERS",
                r#"[{"user_id":"fixture","user_pw":"test-only","db_id":"stable"}]"#,
            )
            .env("TRIAL_USERS", "[]")
            .env("LLM_BACKEND", "llamacpp")
            .env("MAI_RUST_MODEL", "fixture")
            .env("MAI_RUST_PORT", port.to_string())
            .env("LLAMACPP_HOST", "http://127.0.0.1:9")
            .env("MAI_RUST_LLAMA_MODE", "direct")
            .env("VOICE_STT_PROVIDER", "web_speech")
            .env("REMOTE_HOSTING_PROVIDER", "none")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    };
    let first_port = pair();
    let second_port = loop {
        let p = pair();
        if p != first_port {
            break p;
        }
    };
    let mut first = Process(make(first_port).spawn().unwrap());
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if client
                .get(format!("http://127.0.0.1:{first_port}/health"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            assert!(first.0.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let mut second = Process(make(second_port).spawn().unwrap());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = second.0.try_wait().unwrap() {
                assert!(!status.success());
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("second server was not rejected");
    assert!(first.0.try_wait().unwrap().is_none());
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    let mut replacement = Process(make(second_port).spawn().unwrap());
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if client
                .get(format!("http://127.0.0.1:{second_port}/health"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                break;
            }
            assert!(replacement.0.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("server lease did not release after process exit");
}
#[tokio::test]
async fn signal_or_forced_exit_reclaims_web_gateway_model_and_grandchild() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let probe = root.join(format!("router-probe{}", std::env::consts::EXE_SUFFIX));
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
    let grandchild_port = loop {
        let p = pair();
        if ![web_port, model_port, model_port + 1].contains(&p) {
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
            .env("MAI_TEST_GRANDCHILD_PORT", grandchild_port.to_string())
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
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if std::net::TcpStream::connect(("127.0.0.1", grandchild_port)).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    // A router crash must not leave its model child behind when MAI exits.
    #[cfg(unix)]
    assert_eq!(
        unsafe { libc::kill(catalog["pid"].as_u64().unwrap() as i32, libc::SIGKILL) },
        0
    );
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            System::Threading::{
                OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
                PROCESS_TERMINATE,
            },
        };
        let handle = OpenProcess(
            PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            0,
            catalog["pid"].as_u64().unwrap() as u32,
        );
        assert!(!handle.is_null());
        assert_ne!(TerminateProcess(handle, 1), 0);
        assert_eq!(WaitForSingleObject(handle, 5000), 0);
        CloseHandle(handle);
    }
    #[cfg(unix)]
    assert_eq!(
        unsafe { libc::kill(process.0.id() as i32, libc::SIGTERM) },
        0
    );
    #[cfg(windows)]
    process.0.kill().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(exit) = process.0.try_wait().unwrap() {
                assert!(
                    exit.success() == cfg!(unix),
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
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if [web_port, model_port, model_port + 1, grandchild_port]
                .iter()
                .all(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("owned process ports remained occupied");
}
