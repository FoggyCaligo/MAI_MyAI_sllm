use mai_runtime::{
    reasoning_monitor::{Action, Diagnostic, Status},
    validate_arguments, BoxFuture, Call, Engine, Event, Model, ModelInterruption, ModelStep,
    Registry, Tool, ToolSchema,
};
use serde_json::{json, Value};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::sleep};
use tokio_util::sync::CancellationToken;

#[test]
fn complete_schema_validation_rejects_external_refs_and_accepts_nullable_values() {
    let schema = json!({"type":"object","properties":{"value":{"type":["string","null"]},"count":{"type":"integer","minimum":1}},"required":["value","count"],"additionalProperties":false});
    assert!(validate_arguments(&schema, &json!({"value":null,"count":1})).is_ok());
    assert!(validate_arguments(&schema, &json!({"value":"x","count":0})).is_err());
    for reference in [
        "https://example.com/never-fetch-schema.json",
        "file:///never-read-schema.json",
    ] {
        let mut r = Registry::new();
        let mut t = sample_tool(Duration::ZERO, Duration::from_secs(1));
        t.schema.parameters = json!({"type":"object","properties":{"x":{"$ref":reference}}});
        assert!(r.register(t).is_err());
    }
}

struct PagingModel {
    stage: usize,
}
impl Model for PagingModel {
    fn next<'a>(
        &'a mut self,
        history: &'a [mai_runtime::Message],
        _available: &'a [ToolSchema],
    ) -> BoxFuture<'a, Result<ModelStep, String>> {
        let stage = self.stage;
        self.stage += 1;
        Box::pin(async move {
            Ok(match stage {
                0 => ModelStep::Calls(vec![Call {
                    name: "tool_manual".into(),
                    arguments: json!({"tools":["echo","tool_result_read"]}),
                }]),
                1 => invoke(json!({"text":"한글🙂".repeat(1000)})),
                2 => {
                    let result: Value =
                        serde_json::from_str(&history.last().unwrap().content).unwrap();
                    let page = &result["result"];
                    assert_eq!(page["complete"], false);
                    assert!(result["result"].to_string().chars().count() <= 1024);
                    ModelStep::Calls(vec![Call {
                        name: "tool_result_read".into(),
                        arguments: json!({"result_id":page["result_id"],"offset":page["next_offset"],"limit":512}),
                    }])
                }
                3 => {
                    let result: Value =
                        serde_json::from_str(&history.last().unwrap().content).unwrap();
                    assert_eq!(result["ok"], true);
                    assert!(result["result"]["offset"].as_u64().unwrap() > 0);
                    assert!(result["result"]["content"]
                        .as_str()
                        .unwrap()
                        .contains("한글🙂"));
                    ModelStep::Final("paged evidence read".into())
                }
                _ => panic!("unexpected model round"),
            })
        })
    }
}
#[tokio::test]
async fn engine_pages_large_model_result_but_preserves_original_audit_result() {
    let mut engine = Engine::new(
        PagingModel { stage: 0 },
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap()
    .with_tool_result_limit(1024)
    .unwrap();
    let (tx, mut rx) = mpsc::channel(32);
    let out = engine
        .run("read full evidence", &CancellationToken::new(), &tx)
        .await
        .unwrap();
    drop(tx);
    assert_eq!(out.rounds, 4);
    let original = out
        .messages
        .iter()
        .filter(|m| m.role == mai_runtime::Role::Tool)
        .map(|m| serde_json::from_str::<Value>(&m.content).unwrap())
        .find(|m| m["name"] == "echo")
        .unwrap();
    assert_eq!(original["result"]["echo"], "한글🙂".repeat(1000));
    let mut raw = false;
    while let Some(e) = rx.recv().await {
        if let Event::Tool { name, result, .. } = e {
            if name == "echo" {
                assert_eq!(result["echo"], "한글🙂".repeat(1000));
                raw = true;
            }
        }
    }
    assert!(raw);
}

struct FakeModel {
    steps: VecDeque<ModelStep>,
    seen: Vec<Vec<String>>,
    delay: Duration,
}
impl Model for FakeModel {
    fn next<'a>(
        &'a mut self,
        _history: &'a [mai_runtime::Message],
        available: &'a [ToolSchema],
    ) -> BoxFuture<'a, Result<ModelStep, String>> {
        self.seen
            .push(available.iter().map(|s| s.name.clone()).collect());
        let delay = self.delay;
        let response = self.steps.pop_front();
        Box::pin(async move {
            sleep(delay).await;
            response.ok_or_else(|| "exhausted".to_string())
        })
    }
}
fn fake(steps: Vec<ModelStep>, delay: Duration) -> FakeModel {
    FakeModel {
        steps: steps.into(),
        seen: vec![],
        delay,
    }
}
fn sample_tool(delay: Duration, timeout: Duration) -> Tool {
    Tool {
        schema: ToolSchema {
            name: "echo".into(),
            description: "Repeat text".into(),
            parameters: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}),
        },
        timeout,
        invoke: Arc::new(move |args: Value| {
            Box::pin(async move {
                sleep(delay).await;
                Ok(json!({"echo":args["text"]}))
            })
        }),
    }
}
fn registry(delay: Duration, timeout: Duration) -> Registry {
    let mut r = Registry::new();
    r.register(sample_tool(delay, timeout)).unwrap();
    r
}
fn manual() -> ModelStep {
    ModelStep::Calls(vec![Call {
        name: "tool_manual".into(),
        arguments: json!({"tools":["echo"]}),
    }])
}
fn invoke(args: Value) -> ModelStep {
    ModelStep::Calls(vec![Call {
        name: "echo".into(),
        arguments: args,
    }])
}
async fn run(
    engine: &mut Engine<FakeModel>,
    cancellation: &CancellationToken,
) -> (
    Result<mai_runtime::Outcome, mai_runtime::RunError>,
    Vec<Event>,
) {
    let (tx, mut rx) = mpsc::channel(32);
    let result = engine.run("test", cancellation, &tx).await;
    drop(tx);
    let mut events = vec![];
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    (result, events)
}

#[tokio::test]
async fn activation_tool_result_and_final() {
    let model = fake(
        vec![
            manual(),
            invoke(json!({"text":"hello"})),
            ModelStep::Final("done".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let (out, events) = run(&mut engine, &CancellationToken::new()).await;
    assert_eq!(out.unwrap().answer, "done");
    assert_eq!(
        events
            .iter()
            .filter(|x| matches!(x, Event::Final { .. }))
            .count(),
        1
    );
    assert!(events
        .iter()
        .any(|x| matches!(x,Event::Tool{name,ok:true,..} if name=="echo")));
}
#[tokio::test]
async fn invalid_json_does_not_invoke_tool() {
    let model = fake(
        vec![
            manual(),
            invoke(json!({"text":42})),
            ModelStep::Final("recovered".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let (out, events) = run(&mut engine, &CancellationToken::new()).await;
    assert_eq!(out.unwrap().answer, "recovered");
    assert!(events
        .iter()
        .any(|x| matches!(x,Event::Tool{name,ok:false,..} if name=="echo")));
}
#[tokio::test]
async fn timeout_of_tool_is_failure_event_not_success() {
    let model = fake(
        vec![
            manual(),
            invoke(json!({"text":"late"})),
            ModelStep::Final("ack".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(
        model,
        registry(Duration::from_millis(60), Duration::from_millis(5)),
        Duration::from_secs(1),
    )
    .unwrap();
    let (_, events) = run(&mut engine, &CancellationToken::new()).await;
    assert!(events.iter().any(|x| matches!(x,Event::Tool{name,ok:false,result,..} if name=="echo" && result.to_string().contains("timed out"))));
}
#[tokio::test]
async fn model_timeout_prevents_final() {
    let model = fake(
        vec![ModelStep::Final("late".into())],
        Duration::from_millis(50),
    );
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_millis(5),
    )
    .unwrap();
    let (result, events) = run(&mut engine, &CancellationToken::new()).await;
    assert_eq!(result.unwrap_err(), mai_runtime::RunError::ModelTimeout);
    assert!(!events.iter().any(|x| matches!(x, Event::Final { .. })));
}
#[tokio::test]
async fn cancellation_interrupts_inflight_model() {
    let model = fake(
        vec![ModelStep::Final("late".into())],
        Duration::from_secs(10),
    );
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(20),
    )
    .unwrap();
    let token = CancellationToken::new();
    let (tx, mut rx) = mpsc::channel(32);
    let child = token.clone();
    let task = tokio::spawn(async move { engine.run("hello", &child, &tx).await });
    assert!(matches!(rx.recv().await, Some(Event::Started)));
    token.cancel();
    assert_eq!(
        task.await.unwrap().unwrap_err(),
        mai_runtime::RunError::Cancelled
    );
    let mut events = vec![];
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    assert!(events.contains(&Event::Cancelled));
    assert!(!events.iter().any(|x| matches!(x, Event::Final { .. })));
}
#[test]
fn strict_json_validation() {
    let schema = json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"],"additionalProperties":false});
    assert!(validate_arguments(&schema, &json!({"n":3})).is_ok());
    assert!(validate_arguments(&schema, &json!({"n":"3"})).is_err());
    assert!(validate_arguments(&schema, &json!({"n":3,"extra":0})).is_err());
    assert!(validate_arguments(&schema, &json!({})).is_err());
}
#[test]
fn rejected_duplicate_registration_does_not_overwrite() {
    let mut r = registry(Duration::ZERO, Duration::from_secs(1));
    assert!(r
        .register(sample_tool(Duration::ZERO, Duration::from_secs(1)))
        .is_err());
    assert_eq!(r.names(), vec!["echo"]);
}

#[tokio::test]
async fn newly_activated_tool_is_not_callable_in_same_model_round() {
    let model = fake(
        vec![
            ModelStep::Calls(vec![
                Call {
                    name: "tool_manual".into(),
                    arguments: json!({"tools":["echo"]}),
                },
                Call {
                    name: "echo".into(),
                    arguments: json!({"text":"early"}),
                },
            ]),
            invoke(json!({"text":"later"})),
            ModelStep::Final("done".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let (_, events) = run(&mut engine, &CancellationToken::new()).await;
    let calls: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let Event::Tool {
                name, ok, result, ..
            } = e
            {
                (name == "echo").then_some((*ok, result.clone()))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(calls.len(), 2);
    assert!(!calls[0].0);
    assert!(calls[1].0);
}

#[tokio::test]
async fn failed_multi_activation_does_not_partially_enable_tools() {
    let model = fake(
        vec![
            ModelStep::Calls(vec![Call {
                name: "tool_manual".into(),
                arguments: json!({"tools":["echo","missing"]}),
            }]),
            invoke(json!({"text":"forbidden"})),
            ModelStep::Final("handled".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let (_, events) = run(&mut engine, &CancellationToken::new()).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::Tool { ok: false, .. }))
            .count(),
        2
    );
}

#[tokio::test]
async fn empty_prompt_never_calls_model() {
    let model = fake(vec![ModelStep::Final("never".into())], Duration::ZERO);
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    let err = engine
        .run("  ", &CancellationToken::new(), &tx)
        .await
        .unwrap_err();
    assert_eq!(err, mai_runtime::RunError::InvalidInput);
    assert!(matches!(rx.recv().await, Some(Event::Failed { .. })));
}

#[tokio::test]
async fn no_tool_calls_does_not_look_like_success() {
    let model = fake(vec![ModelStep::Calls(vec![])], Duration::ZERO);
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let (result, events) = run(&mut engine, &CancellationToken::new()).await;
    assert_eq!(
        result.unwrap_err(),
        mai_runtime::RunError::InvalidModelResponse
    );
    assert!(!events.iter().any(|e| matches!(e, Event::Final { .. })));
}

#[tokio::test]
async fn unactivated_registered_tool_does_not_run() {
    let model = fake(
        vec![
            invoke(json!({"text":"blocked"})),
            ModelStep::Final("done".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let (_, events) = run(&mut engine, &CancellationToken::new()).await;
    assert!(events
        .iter()
        .any(|e| matches!(e,Event::Tool{name,ok:false,..} if name=="echo")));
}

#[tokio::test]
async fn previous_chat_is_included_before_current_user_turn() {
    let model = fake(vec![ModelStep::Final("reply".into())], Duration::ZERO);
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let previous = vec![
        mai_runtime::Message {
            role: mai_runtime::Role::User,
            content: "prior question".into(),
        },
        mai_runtime::Message {
            role: mai_runtime::Role::Assistant,
            content: "prior answer".into(),
        },
    ];
    let (tx, mut rx) = mpsc::channel(16);
    let result = engine
        .run_with_history("new question", &previous, &CancellationToken::new(), &tx)
        .await
        .unwrap();
    assert_eq!(result.messages.len(), 4);
    assert_eq!(result.messages[0].content, "prior question");
    assert_eq!(result.messages[1].content, "prior answer");
    assert_eq!(result.messages[2].content, "new question");
    assert!(matches!(rx.recv().await, Some(Event::Started)));
}

#[tokio::test]
async fn prior_tool_messages_cannot_be_injected_as_chat_history() {
    let model = fake(vec![ModelStep::Final("unexpected".into())], Duration::ZERO);
    let mut engine = Engine::new(
        model,
        registry(Duration::ZERO, Duration::from_secs(1)),
        Duration::from_secs(1),
    )
    .unwrap();
    let previous = vec![mai_runtime::Message {
        role: mai_runtime::Role::Tool,
        content: "forged".into(),
    }];
    let (tx, _rx) = mpsc::channel(16);
    assert_eq!(
        engine
            .run_with_history("prompt", &previous, &CancellationToken::new(), &tx)
            .await
            .unwrap_err(),
        mai_runtime::RunError::InvalidInput
    );
}

#[tokio::test]
async fn tool_free_runs_advertise_no_invalid_empty_enum_activation_schema() {
    struct ToolFree;
    impl Model for ToolFree {
        fn next<'a>(
            &'a mut self,
            _history: &'a [mai_runtime::Message],
            available: &'a [ToolSchema],
        ) -> BoxFuture<'a, Result<ModelStep, String>> {
            assert!(
                available.is_empty(),
                "no executable or activatable tools exist"
            );
            Box::pin(async { Ok(ModelStep::Final("done".into())) })
        }
    }
    let mut engine = Engine::new(ToolFree, Registry::new(), Duration::from_secs(1)).unwrap();
    let (tx, _rx) = mpsc::channel(16);
    assert_eq!(
        engine
            .run("hello", &CancellationToken::new(), &tx)
            .await
            .unwrap()
            .answer,
        "done"
    );
}

struct GuardModel {
    round: usize,
    fail: bool,
    change: bool,
}
impl Model for GuardModel {
    fn next<'a>(
        &'a mut self,
        _: &'a [mai_runtime::Message],
        _: &'a [ToolSchema],
    ) -> BoxFuture<'a, Result<ModelStep, String>> {
        self.round += 1;
        let round = self.round;
        let step = if !self.fail && self.change && round > 41 {
            ModelStep::Final("done".into())
        } else {
            let call = if round == 1 {
                Call {
                    name: "tool_manual".into(),
                    arguments: json!({"tools":["echo"]}),
                }
            } else {
                Call {
                    name: "echo".into(),
                    arguments: json!({"text": if self.change { round.to_string() } else {"unchanged".into()} }),
                }
            };
            ModelStep::Calls(vec![call])
        };
        Box::pin(async move { Ok(step) })
    }
}
#[tokio::test]
async fn repeated_identical_failures_stop_before_executing_another_unchanged_call() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let executed = count.clone();
    let mut tools = Registry::new();
    tools.register(Tool{schema:ToolSchema{name:"echo".into(),description:"probe".into(),parameters:json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false})},timeout:Duration::from_secs(1),invoke:Arc::new(move |_|{executed.fetch_add(1,Ordering::SeqCst);Box::pin(async{Err("denied".into())})})}).unwrap();
    let mut engine = Engine::new(
        GuardModel {
            round: 0,
            fail: true,
            change: false,
        },
        tools,
        Duration::from_secs(1),
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel(128);
    assert!(matches!(
        engine.run("test", &CancellationToken::new(), &tx).await,
        Err(mai_runtime::RunError::Guard(_))
    ));
    assert_eq!(count.load(Ordering::SeqCst), 5);
}
#[tokio::test]
async fn changed_successful_calls_are_not_stopped_by_a_fixed_round_limit() {
    let mut tools = Registry::new();
    tools.register(Tool{schema:ToolSchema{name:"echo".into(),description:"probe".into(),parameters:json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false})},timeout:Duration::from_secs(1),invoke:Arc::new(move |args|Box::pin(async move{Ok(args)}))}).unwrap();
    let mut engine = Engine::new(
        GuardModel {
            round: 0,
            fail: false,
            change: true,
        },
        tools,
        Duration::from_secs(1),
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel(128);
    let outcome = engine
        .run("test", &CancellationToken::new(), &tx)
        .await
        .unwrap();
    assert_eq!(outcome.rounds, 42);
    assert_eq!(outcome.answer, "done");
}

#[tokio::test]
async fn required_tool_activation_rejects_false_final_then_accepts_real_invocation() {
    let mut tools = registry(Duration::ZERO, Duration::from_secs(1));
    tools.require_invocation("echo").unwrap();
    let model = fake(
        vec![
            manual(),
            ModelStep::Final("claimed success without execution".into()),
            invoke(json!({"text":"actually run"})),
            ModelStep::Final("actual receipt observed".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(model, tools, Duration::from_secs(1)).unwrap();
    let (out, events) = run(&mut engine, &CancellationToken::new()).await;
    assert_eq!(out.unwrap().answer, "actual receipt observed");
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Recovery { recovery, details, .. }
            if recovery == "required_tool_not_invoked"
                && details["pending_tools"] == json!(["echo"])
    )));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Tool { name, .. } if name == "echo"))
            .count(),
        1
    );
}

#[tokio::test]
async fn required_tool_activation_fails_after_one_structural_retry() {
    let mut tools = registry(Duration::ZERO, Duration::from_secs(1));
    tools.require_invocation("echo").unwrap();
    let model = fake(
        vec![
            manual(),
            ModelStep::Final("first false claim".into()),
            ModelStep::Final("second false claim".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(model, tools, Duration::from_secs(1)).unwrap();
    let (out, events) = run(&mut engine, &CancellationToken::new()).await;
    assert!(
        matches!(out, Err(mai_runtime::RunError::Guard(message)) if message.contains("never invoked"))
    );
    assert!(!events
        .iter()
        .any(|event| matches!(event, Event::Final { .. })));
}

fn repeated_reasoning() -> ModelStep {
    ModelStep::Interrupted(ModelInterruption::RepeatedReasoning(Diagnostic {
        status: Status::RepetitionSuspected,
        thinking_chars: 6000,
        content_chars: 0,
        tool_fragment_count: 0,
        tool_call_ready_count: 0,
        repetition_mode: None,
        repeat_checks: 2,
        recent_similarity: 0.98,
        semantic_validity: "not_assessed",
        action: Action::InterruptAndRetry,
    }))
}

#[tokio::test]
async fn repeated_reasoning_recovers_without_becoming_a_partial_answer() {
    let model = fake(
        vec![
            repeated_reasoning(),
            repeated_reasoning(),
            repeated_reasoning(),
            ModelStep::Final("recovered".into()),
        ],
        Duration::ZERO,
    );
    let mut engine = Engine::new(model, Registry::new(), Duration::from_secs(1)).unwrap();
    let (out, events) = run(&mut engine, &CancellationToken::new()).await;
    let out = out.unwrap();
    assert_eq!(out.answer, "recovered");
    assert_eq!(out.rounds, 4);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                Event::Recovery { recovery, .. } if recovery == "reasoning_loop_interrupted"
            ))
            .count(),
        3
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Final { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn terminal_effect_accepts_only_a_final_answer_after_success() {
    for extra_call in [false, true] {
        let mut r = registry(Duration::ZERO, Duration::from_secs(1));
        r.mark_terminal("echo").unwrap();
        let mut calls = vec![Call {
            name: "echo".into(),
            arguments: json!({"text":"accepted"}),
        }];
        if extra_call {
            calls.push(Call {
                name: "echo".into(),
                arguments: json!({"text":"must not run"}),
            });
        }
        let model = fake(
            vec![
                manual(),
                ModelStep::Calls(calls),
                ModelStep::Final("handoff accepted".into()),
            ],
            Duration::ZERO,
        );
        let mut engine = Engine::new(model, r, Duration::from_secs(1)).unwrap();
        let (out, events) = run(&mut engine, &CancellationToken::new()).await;
        if extra_call {
            assert!(matches!(out, Err(mai_runtime::RunError::Guard(_))));
        } else {
            assert_eq!(out.unwrap().answer, "handoff accepted");
            assert!(events
                .iter()
                .any(|e| matches!(e,Event::Round{number:3,callable}if callable.is_empty())));
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e,Event::Tool{name,..}if name=="echo"))
                .count(),
            1
        );
    }
}
#[tokio::test]
async fn failed_terminal_effect_remains_recoverable_and_later_calls_after_success_are_refused() {
    let mut r = Registry::new();
    let mut tool = sample_tool(Duration::ZERO, Duration::from_secs(1));
    tool.invoke = Arc::new(|_| Box::pin(async { Err("preflight refused".into()) }));
    r.register(tool).unwrap();
    r.mark_terminal("echo").unwrap();
    let mut engine = Engine::new(
        fake(
            vec![
                manual(),
                invoke(json!({"text":"x"})),
                ModelStep::Final("no restart".into()),
            ],
            Duration::ZERO,
        ),
        r,
        Duration::from_secs(1),
    )
    .unwrap();
    assert!(run(&mut engine, &CancellationToken::new()).await.0.is_ok());
    let mut r = registry(Duration::ZERO, Duration::from_secs(1));
    r.mark_terminal("echo").unwrap();
    let mut engine = Engine::new(
        fake(
            vec![
                manual(),
                invoke(json!({"text":"accepted"})),
                invoke(json!({"text":"forbidden"})),
            ],
            Duration::ZERO,
        ),
        r,
        Duration::from_secs(1),
    )
    .unwrap();
    assert!(matches!(
        run(&mut engine, &CancellationToken::new()).await.0,
        Err(mai_runtime::RunError::Guard(_))
    ));
}
