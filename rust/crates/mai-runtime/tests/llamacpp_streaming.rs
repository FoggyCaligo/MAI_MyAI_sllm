use mai_runtime::{
    llamacpp::{LlamaConfig, LlamaCpp},
    stream_completion::StreamProgress,
    Engine, Message, Model, ModelStep, Registry, Role, RunError,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch, Semaphore},
};
use tokio_util::sync::CancellationToken;

async fn request(socket: &mut TcpStream) -> Value {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let n = socket.read(&mut buffer).await.unwrap();
        assert_ne!(n, 0);
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(split) = bytes.windows(4).position(|p| p == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&bytes[..split]);
            let len = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            if bytes.len() >= split + 4 + len {
                return serde_json::from_slice(&bytes[split + 4..split + 4 + len]).unwrap();
            }
        }
    }
}
async fn serve(
    responses: Vec<(u16, &'static str, String)>,
) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut seen = vec![];
        for (status, mime, body) in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            seen.push(request(&mut socket).await);
            let head=format!("HTTP/1.1 {status} Test\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len());
            socket.write_all(head.as_bytes()).await.unwrap();
            for part in body.as_bytes().chunks(7) {
                socket.write_all(part).await.unwrap();
            }
        }
        seen
    });
    (url, task)
}
fn frame(delta: Value, finish: Value) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    )
}
fn config(endpoint: String) -> LlamaConfig {
    LlamaConfig {
        endpoint,
        model: "local".into(),
        max_output_tokens: 128,
    }
}
fn history() -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: "hello".into(),
    }]
}
fn model(host: String) -> (LlamaCpp, watch::Receiver<StreamProgress>) {
    let (tx, rx) = watch::channel(StreamProgress::default());
    (
        LlamaCpp::new(config(host))
            .unwrap()
            .with_streaming(tx)
            .unwrap(),
        rx,
    )
}
#[tokio::test]
async fn streaming_answer_and_thinking_survive_fragmented_http_bytes() {
    let body = frame(
        json!({"role":"assistant","reasoning_content":"생각 중"}),
        Value::Null,
    ) + &frame(json!({"content":"완성 답변"}), json!("stop"))
        + "data: [DONE]\n\n";
    let (host, server) = serve(vec![(200, "text/event-stream; charset=utf-8", body)]).await;
    let (mut model, progress) = model(host);
    assert_eq!(
        model.next(&history(), &[]).await.unwrap(),
        ModelStep::Final("완성 답변".into())
    );
    let progress = progress.borrow().clone();
    assert_eq!(progress.thinking, "생각 중");
    assert!(progress.complete);
    assert_eq!(progress.round, 1);
    assert_eq!(server.await.unwrap()[0]["stream"], true);
}
#[tokio::test]
async fn fragment_assembly_preserves_ids_and_resets_progress_for_next_round() {
    let body = frame(
        json!({"reasoning_content":"first thought","tool_calls":[{"index":0,"id":"call-a","function":{"name":"tool_","arguments":"{\"tools\":"}}]}),
        Value::Null,
    ) + &frame(
        json!({"tool_calls":[{"index":0,"function":{"name":"manual","arguments":"[]}"}}]}),
        json!("tool_calls"),
    ) + "data: [DONE]\n\n";
    let final_body = frame(json!({"content":"done"}), json!("stop")) + "data: [DONE]\n\n";
    let (host, server) = serve(vec![
        (200, "text/event-stream", body),
        (200, "text/event-stream", final_body),
    ])
    .await;
    let (mut model, progress) = model(host);
    let mut history = history();
    let ModelStep::Calls(calls) = model.next(&history, &[]).await.unwrap() else {
        panic!("calls expected")
    };
    assert_eq!(calls[0].name, "tool_manual");
    assert_eq!(calls[0].arguments, json!({"tools":[]}));
    history.push(Message {
        role: Role::Tool,
        content: json!({"name":"tool_manual","ok":false,"result":{"error":"empty activation"}})
            .to_string(),
    });
    model.next(&history, &[]).await.unwrap();
    assert_eq!(progress.borrow().round, 2);
    assert_eq!(progress.borrow().thinking, "");
    let sent = server.await.unwrap();
    assert_eq!(sent[1]["messages"][1]["tool_calls"][0]["id"], "call-a");
    assert_eq!(sent[1]["messages"][2]["tool_call_id"], "call-a");
}
#[tokio::test]
async fn truncated_or_invalid_tool_stream_never_reaches_execution() {
    let call = json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"tool_manual","arguments":"{\"tools\":[]}"}}]});
    for body in [
        frame(call, json!("tool_calls")),
        frame(json!({"content":"partial"}), json!("length")) + "data: [DONE]\n\n",
        frame(
            json!({"tool_calls":[{"index":0,"function":{"name":"tool_manual","arguments":"{"}}]}),
            json!("tool_calls"),
        ) + "data: [DONE]\n\n",
    ] {
        let (host, server) = serve(vec![(200, "text/event-stream", body)]).await;
        let (model, progress) = model(host);
        let mut engine = Engine::new(model, Registry::new(), Duration::from_secs(5)).unwrap();
        let (tx, mut rx) = mpsc::channel(32);
        assert!(matches!(
            engine.run("test", &CancellationToken::new(), &tx).await,
            Err(RunError::Model(_))
        ));
        drop(tx);
        while let Some(event) = rx.recv().await {
            assert!(!matches!(
                event,
                mai_runtime::Event::Tool { .. } | mai_runtime::Event::Final { .. }
            ));
        }
        assert!(!progress.borrow().complete);
        assert_eq!(server.await.unwrap().len(), 1);
    }
}
#[tokio::test]
async fn json_compatibility_is_explicit_without_retry_and_http_errors_keep_original_body() {
    for (status,mime,body,ok) in [
        (200,"application/json",json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"legacy"}}]}).to_string(),true),
        (400,"application/json","model context exhausted".into(),false),
        (200,"text/plain","data: [DONE]\n\n".into(),false),
    ] {
        let (host,server)=serve(vec![(status,mime,body)]).await;let (mut model,progress)=model(host);
        let result=model.next(&history(),&[]).await;
        assert_eq!(result.is_ok(),ok);
        if status==400 {let error=result.unwrap_err();assert!(error.contains("400")&&error.contains("model context exhausted"));}
        assert_eq!(progress.borrow().complete,ok);assert_eq!(server.await.unwrap().len(),1);
    }
}

#[tokio::test]
async fn repeated_reasoning_stream_is_interrupted_and_recovered_without_partial_replay() {
    let phrase =
        "origin branches must be recounted one by one before returning to the same premise. "
            .repeat(32);
    let repeated = frame(json!({"reasoning_content":phrase}), Value::Null)
        + &frame(json!({"reasoning_content":phrase}), Value::Null);
    let final_body =
        frame(json!({"content":"recovered answer"}), json!("stop")) + "data: [DONE]\n\n";
    let (host, server) = serve(vec![
        (200, "text/event-stream", repeated),
        (200, "text/event-stream", final_body),
    ])
    .await;
    let (model, _progress) = model(host);
    let mut engine = Engine::new(model, Registry::new(), Duration::from_secs(10)).unwrap();
    let (tx, mut rx) = mpsc::channel(32);
    let result = engine
        .run("test", &CancellationToken::new(), &tx)
        .await
        .unwrap();
    assert_eq!(result.answer, "recovered answer");
    assert_eq!(result.rounds, 2);
    drop(tx);
    let mut recovery = None;
    while let Some(event) = rx.recv().await {
        if let mai_runtime::Event::Recovery {
            recovery: kind,
            details,
            ..
        } = event
        {
            if kind == "reasoning_loop_interrupted" {
                recovery = Some(details);
            }
        }
    }
    let recovery = recovery.unwrap();
    assert_eq!(recovery["status"], "repetition_suspected");
    assert_eq!(recovery["action"], "interrupt_and_retry");
    let sent = server.await.unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["role"] == "system"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("REASONING_LOOP_DETECTED"))
        }));
}

// A live stream holds its socket after publishing a thinking fragment. This
// proves both provisional visibility and cancellation while HTTP is still open.
async fn held_stream() -> (String, Arc<Semaphore>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    let release = Arc::new(Semaphore::new(0));
    let gate = release.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        request(&mut socket).await;
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        socket
            .write_all(
                (frame(json!({"role":"assistant"}), Value::Null)
                    + &frame(json!({"reasoning_content":"still generating"}), Value::Null))
                    .as_bytes(),
            )
            .await
            .unwrap();
        gate.acquire().await.unwrap().forget();
        let mut byte = [0];
        let n = socket.read(&mut byte).await.unwrap_or(0);
        assert_eq!(n, 0);
    });
    (host, release, server)
}
async fn wait_for_thinking(progress: &mut watch::Receiver<StreamProgress>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !progress.borrow().thinking.is_empty() {
                break;
            }
            progress.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
}
#[tokio::test]
async fn thinking_is_visible_before_completion_and_cancellation_closes_the_http_request() {
    let (host, release, server) = held_stream().await;
    let (model, mut progress) = model(host);
    let mut engine = Engine::new(model, Registry::new(), Duration::from_secs(10)).unwrap();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let (tx, _rx) = mpsc::channel(32);
    let task = tokio::spawn(async move { engine.run("test", &token, &tx).await });
    wait_for_thinking(&mut progress).await;
    assert!(!task.is_finished());
    assert!(!progress.borrow().complete);
    cancel.cancel();
    assert_eq!(task.await.unwrap().unwrap_err(), RunError::Cancelled);
    release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
#[tokio::test]
async fn absolute_model_timeout_discards_an_open_stream_and_closes_its_socket() {
    let (host, release, server) = held_stream().await;
    let (model, mut progress) = model(host);
    let mut engine = Engine::new(model, Registry::new(), Duration::from_secs(1)).unwrap();
    let (tx, _rx) = mpsc::channel(32);
    let task =
        tokio::spawn(async move { engine.run("test", &CancellationToken::new(), &tx).await });
    wait_for_thinking(&mut progress).await;
    assert_eq!(task.await.unwrap().unwrap_err(), RunError::ModelTimeout);
    assert!(!progress.borrow().complete);
    release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
