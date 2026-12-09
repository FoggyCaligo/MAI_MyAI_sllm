//! Test-only native HTTP process. No model or inference is simulated.
use std::{
    io::{Read, Write},
    net::TcpListener,
};
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let value = |key: &str| args.windows(2).find(|v| v[0] == key).unwrap()[1].clone();
    {
        if args.get(1).map(String::as_str) == Some("--grandchild-port") {
            let listener =
                TcpListener::bind(format!("127.0.0.1:{}", value("--grandchild-port"))).unwrap();
            for stream in listener.incoming() {
                drop(stream.unwrap());
            }
            return;
        }
        if let Ok(port) = std::env::var("MAI_TEST_GRANDCHILD_PORT") {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--grandchild-port", &port])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
        }
    }
    let ini = std::fs::read_to_string(value("--models-preset")).unwrap();
    let id = ini
        .lines()
        .find(|s| s.starts_with("[gguf-"))
        .unwrap()
        .trim_matches(['[', ']']);
    let fit_enabled = ini.lines().any(|line| line == "fit = on");
    let memory_margin = value("--models-memory-margin");
    let port = value("--port");
    let listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let mut buf = [0; 16384];
        let _ = stream.read(&mut buf);
        let body = format!(
            "{{\"pid\":{},\"fit_enabled\":{fit_enabled},\"memory_margin\":{memory_margin},\"data\":[{{\"id\":\"{id}\",\"status\":{{\"value\":\"loaded\"}}}}]}}",
            std::process::id(),
        );
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    }
}
