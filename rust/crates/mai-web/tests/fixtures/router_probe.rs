//! Test-only native HTTP process. No model or inference is simulated.
use std::{
    io::{Read, Write},
    net::TcpListener,
};
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let value = |key: &str| args.windows(2).find(|v| v[0] == key).unwrap()[1].clone();
    let ini = std::fs::read_to_string(value("--models-preset")).unwrap();
    let id = ini
        .lines()
        .find(|s| s.starts_with("[gguf-"))
        .unwrap()
        .trim_matches(['[', ']']);
    let port = value("--port");
    let listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    for stream in listener.incoming() {
        let mut stream = stream.unwrap();
        let mut buf = [0; 16384];
        let _ = stream.read(&mut buf);
        let body = format!(
            "{{\"pid\":{},\"data\":[{{\"id\":\"{id}\",\"status\":{{\"value\":\"loaded\"}}}}]}}",
            std::process::id()
        );
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    }
}
