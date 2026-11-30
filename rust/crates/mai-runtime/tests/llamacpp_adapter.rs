use mai_runtime::{
    llamacpp::{LlamaConfig, LlamaCpp},
    Message, Model, ModelStep, Role, ToolSchema,
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

async fn serve(responses: Vec<Value>) -> (String, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut captured = vec![];
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..read]);
                let Some(split) = bytes.windows(4).position(|x| x == b"\r\n\r\n") else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&bytes[..split]);
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        (key.trim().eq_ignore_ascii_case("content-length"))
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if bytes.len() >= split + 4 + length {
                    break;
                }
            }
            let split = bytes.windows(4).position(|x| x == b"\r\n\r\n").unwrap();
            captured.push(serde_json::from_slice::<Value>(&bytes[split + 4..]).unwrap());
            let body = response.to_string();
            let response=format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        captured
    });
    (url, task)
}
fn config(endpoint: String) -> LlamaConfig {
    LlamaConfig {
        endpoint,
        model: "gguf-test".into(),
        max_output_tokens: 128,
    }
}
fn user() -> Vec<Message> {
    vec![Message {
        role: Role::User,
        content: "hello".into(),
    }]
}
fn manual() -> Vec<ToolSchema> {
    vec![ToolSchema {
        name: "tool_manual".into(),
        description: "Activate tools".into(),
        parameters: json!({"type":"object","properties":{"tools":{"type":"array","items":{"type":"string"}}}}),
    }]
}
#[tokio::test]
async fn private_image_parts_attach_only_to_current_user_and_survive_tool_round() {
    let (host,task)=serve(vec![
        json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":"image-call","type":"function","function":{"name":"tool_manual","arguments":"{\"tools\":[\"echo\"]}"}}]}}]}),
        json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"done"}}]})
    ]).await;
    let image = json!({"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8="}});
    let mut model = LlamaCpp::new(config(host))
        .unwrap()
        .with_images(vec![image.clone()])
        .unwrap()
        .with_system_prompt("native policy".into())
        .unwrap();
    let mut history = vec![
        Message {
            role: Role::User,
            content: "old question".into(),
        },
        Message {
            role: Role::Assistant,
            content: "old answer".into(),
        },
        Message {
            role: Role::User,
            content: "current picture".into(),
        },
    ];
    assert!(matches!(
        model.next(&history, &manual()).await.unwrap(),
        ModelStep::Calls(_)
    ));
    history.push(Message {
        role: Role::Tool,
        content: json!({"name":"tool_manual","ok":true,"result":{"activated":true}}).to_string(),
    });
    model.next(&history, &manual()).await.unwrap();
    let requests = task.await.unwrap();
    for request in &requests {
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[0]["content"], "native policy");
        assert_eq!(messages[1]["content"], "old question");
        assert_eq!(messages[3]["content"][0]["text"], "current picture");
        assert_eq!(messages[3]["content"][1], image);
        assert_eq!(
            messages.iter().filter(|m| m["content"].is_array()).count(),
            1
        );
    }
}
#[tokio::test]
async fn sends_correct_chat_payload_and_returns_final() {
    let (host,task)=serve(vec![json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"안녕"}}]})]).await;
    let mut model = LlamaCpp::new(config(host)).unwrap();
    assert_eq!(
        model.next(&user(), &manual()).await.unwrap(),
        ModelStep::Final("안녕".into())
    );
    let sent = task.await.unwrap();
    assert_eq!(sent[0]["model"], "gguf-test");
    assert_eq!(sent[0]["tools"][0]["function"]["name"], "tool_manual");
    assert_eq!(sent[0]["cache_prompt"], true);
}
#[tokio::test]
async fn maps_assistant_calls_and_correlated_tool_results() {
    let (host,task)=serve(vec![
        json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":"call-x","type":"function","function":{"name":"tool_manual","arguments":"{\"tools\":[\"echo\"]}"}}]}}]}),
        json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"done"}}]}),
    ]).await;
    let mut model = LlamaCpp::new(config(host)).unwrap();
    let history = user();
    let step = model.next(&history, &manual()).await.unwrap();
    assert!(matches!(step, ModelStep::Calls(_)));
    let mut history = history;
    history.push(Message {
        role: Role::Tool,
        content: json!({"name":"tool_manual","ok":true,"result":{"activated":true}}).to_string(),
    });
    assert_eq!(
        model.next(&history, &manual()).await.unwrap(),
        ModelStep::Final("done".into())
    );
    let sent = task.await.unwrap();
    assert_eq!(sent[1]["messages"][1]["tool_calls"][0]["id"], "call-x");
    assert_eq!(sent[1]["messages"][2]["tool_call_id"], "call-x");
    assert_eq!(sent[1]["messages"][2]["role"], "tool");
}
#[tokio::test]
async fn rejects_truncated_generation() {
    let (host,task)=serve(vec![json!({"choices":[{"finish_reason":"length","message":{"role":"assistant","content":"partial"}}]})]).await;
    let mut model = LlamaCpp::new(config(host)).unwrap();
    assert!(model
        .next(&user(), &manual())
        .await
        .unwrap_err()
        .contains("truncated"));
    task.await.unwrap();
}
#[tokio::test]
async fn rejects_invalid_tool_call_arguments() {
    let (host,task)=serve(vec![json!({"choices":[{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"echo","arguments":"{bad"}}]}}]})]).await;
    let mut model = LlamaCpp::new(config(host)).unwrap();
    assert!(model
        .next(&user(), &manual())
        .await
        .unwrap_err()
        .contains("invalid JSON"));
    task.await.unwrap();
}

#[tokio::test]
async fn model_receives_bounded_prior_user_assistant_history() {
    let (host,task)=serve(vec![json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"continued"}}]})]).await;
    let mut model = LlamaCpp::new(config(host)).unwrap();
    let history = vec![
        Message {
            role: Role::User,
            content: "earlier question".into(),
        },
        Message {
            role: Role::Assistant,
            content: "earlier answer".into(),
        },
        Message {
            role: Role::User,
            content: "followup".into(),
        },
    ];
    assert_eq!(
        model.next(&history, &manual()).await.unwrap(),
        ModelStep::Final("continued".into())
    );
    let requests = task.await.unwrap();
    assert_eq!(requests[0]["messages"][0]["role"], "user");
    assert_eq!(requests[0]["messages"][1]["role"], "assistant");
    assert_eq!(requests[0]["messages"][2]["content"], "followup");
}

fn completed_turn() -> mai_runtime::memory_postprocess::CompletedTurn {
    let outcome = mai_runtime::Outcome {
        answer: "new final".into(),
        rounds: 1,
        messages: vec![],
    };
    mai_runtime::memory_postprocess::CompletedTurn::from_outcome(
        "latest user",
        &[Message {
            role: Role::Assistant,
            content: "previous topic".into(),
        }],
        &outcome,
    )
    .unwrap()
}
#[tokio::test]
async fn fact_extractor_uses_separate_strict_json_request_without_tools() {
    use mai_runtime::memory_postprocess::{FactExtractor, LlamaFactExtractor};
    let (host,task)=serve(vec![json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"{\"facts\":[\" 새 사실 \",\"새 사실\"]}"}}]})]).await;
    let mut extractor = LlamaFactExtractor::new(config(host)).unwrap();
    assert_eq!(
        extractor.extract(&completed_turn()).await.unwrap(),
        vec!["새 사실"]
    );
    let requests = task.await.unwrap();
    assert_eq!(requests[0]["tools"], json!([]));
    assert_eq!(
        requests[0]["response_format"]["json_schema"]["strict"],
        true
    );
    let payload: Value =
        serde_json::from_str(requests[0]["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(payload["previous_assistant_message"], "previous topic");
    assert_eq!(payload["assistant_final_answer"], "new final");
}
#[tokio::test]
async fn fact_extractor_rejects_malformed_schema_truncation_and_tool_calls() {
    use mai_runtime::memory_postprocess::{FactExtractor, LlamaFactExtractor};
    let invalid = [
        json!({"facts":[1]}),
        json!({"facts":[" "]}),
        json!({"facts":[],"extra":true}),
        json!({"facts":"wrong"}),
        json!({}),
    ];
    let mut responses:Vec<_>=invalid.iter().map(|body|json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":body.to_string()}}]})).collect();
    responses.push(json!({"choices":[{"finish_reason":"length","message":{"role":"assistant","content":"{\"facts\":[]}"}}]}));
    responses.push(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"{\"facts\":[]}","tool_calls":[{}]}}]}));
    let count = responses.len();
    let (host, task) = serve(responses).await;
    let mut extractor = LlamaFactExtractor::new(config(host)).unwrap();
    for _ in 0..count {
        assert!(extractor.extract(&completed_turn()).await.is_err());
    }
    task.await.unwrap();
}

#[tokio::test]
async fn explicit_function_selection_is_forwarded_without_changing_auto_default() {
    use mai_runtime::llamacpp::ToolSelection;
    let (host,server)=serve(vec![json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
        "tool_calls":[{"id":"chosen","function":{"name":"tool_manual","arguments":"{\"tools\":[\"echo\"]}"}}]}}]})]).await;
    let mut model = LlamaCpp::new(config(host)).unwrap();
    model.set_tool_selection(ToolSelection::Function("tool_manual".into()));
    assert!(matches!(
        model.next(&user(), &manual()).await.unwrap(),
        ModelStep::Calls(_)
    ));
    assert_eq!(
        server.await.unwrap()[0]["tool_choice"],
        json!({"type":"function","function":{"name":"tool_manual"}})
    );
    let (host,server)=serve(vec![json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"auto"}}]})]).await;
    let mut model = LlamaCpp::new(config(host)).unwrap();
    model.next(&user(), &[]).await.unwrap();
    assert!(server.await.unwrap()[0].get("tool_choice").is_none());
}
#[tokio::test]
async fn explicit_selection_cannot_force_an_unadvertised_tool() {
    use mai_runtime::llamacpp::ToolSelection;
    for (selection, schemas) in [
        (ToolSelection::Function("not-registered".into()), manual()),
        (ToolSelection::Required, vec![]),
    ] {
        let mut model = LlamaCpp::new(config("http://127.0.0.1:9".into())).unwrap();
        model.set_tool_selection(selection);
        let error = model.next(&user(), &schemas).await.unwrap_err();
        assert!(error.contains("advertised"), "{error}");
    }
}
#[tokio::test]
async fn server_must_obey_explicit_required_none_and_function_selection() {
    use mai_runtime::llamacpp::ToolSelection;
    let call = json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,
        "tool_calls":[{"id":"a","function":{"name":"other","arguments":"{}"}}]}}]});
    for (selection, response) in [
        (ToolSelection::None, call.clone()),
        (ToolSelection::Function("tool_manual".into()), call),
        (
            ToolSelection::Required,
            json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"no call"}}]}),
        ),
    ] {
        let (host, server) = serve(vec![response]).await;
        let mut model = LlamaCpp::new(config(host)).unwrap();
        model.set_tool_selection(selection);
        assert!(model.next(&user(), &manual()).await.is_err());
        server.await.unwrap();
    }
}
