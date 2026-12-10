//! Native, async, JSON-based MAI agent engine.
//! This crate has no MCP/verifier dependency and does not modify the legacy UI.
//! Supported contracts and remaining transition gates are documented in rust/docs/replacement.md.

pub mod aside_browser;
pub mod client_scratch;
pub mod documents;
pub mod file_mutations;
pub mod llamacpp;
pub mod market;
pub mod memory_postprocess;
pub mod native_memory;
pub mod native_memory_write;
pub mod native_tools;
pub mod prompts;
pub mod reasoning_monitor;
mod sentence_breaker;
pub mod stream_completion;
pub mod supervisor;
pub mod symbols;
pub mod terminal;
pub mod terminal_sessions;
pub mod tool_results;
pub mod web;
pub mod working_memory;
pub mod workspace_route;
pub mod workspace_tools;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type ToolFn = Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModelStep {
    Final(String),
    Calls(Vec<Call>),
    Interrupted(ModelInterruption),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ModelInterruption {
    RepeatedReasoning(reasoning_monitor::Diagnostic),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

pub trait Model: Send {
    fn next<'a>(
        &'a mut self,
        history: &'a [Message],
        available: &'a [ToolSchema],
    ) -> BoxFuture<'a, Result<ModelStep, String>>;

    /// Replace the latest internal recovery notice without replaying an
    /// incomplete assistant response. Stateless test models need no mutation.
    fn recover(&mut self, _instruction: &str) -> Result<(), String> {
        Ok(())
    }
}

pub struct Tool {
    pub schema: ToolSchema,
    pub invoke: ToolFn,
    pub timeout: Duration,
}

#[derive(Default)]
pub struct Registry {
    tools: BTreeMap<String, Tool>,
    terminal: BTreeSet<String>,
    invocation_required: BTreeSet<String>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Tool) -> Result<(), String> {
        let name = tool.schema.name.clone();
        if name.trim().is_empty() || name == "tool_manual" {
            return Err("invalid or reserved tool name".into());
        }
        if tool.timeout.is_zero() || self.tools.contains_key(&name) {
            return Err(format!("invalid timeout or duplicate tool: {name}"));
        }
        validate_schema(&tool.schema.parameters)?;
        self.tools.insert(name, tool);
        Ok(())
    }

    /// Move an existing tool definition for routing without re-declaring its schema.
    pub fn take(&mut self, name: &str) -> Option<Tool> {
        self.terminal.remove(name);
        self.invocation_required.remove(name);
        self.tools.remove(name)
    }

    pub fn require_invocation(&mut self, name: &str) -> Result<(), String> {
        if !self.tools.contains_key(name) {
            return Err("required invocation needs a registered tool".into());
        }
        self.invocation_required.insert(name.into());
        Ok(())
    }

    pub fn mark_terminal(&mut self, name: &str) -> Result<(), String> {
        if !self.tools.contains_key(name) {
            return Err("terminal effect requires a registered tool".into());
        }
        self.terminal.insert(name.into());
        self.invocation_required.insert(name.into());
        Ok(())
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Started,
    Round {
        number: usize,
        callable: Vec<String>,
    },
    ModelCompleted {
        number: usize,
        elapsed_ms: u64,
        outcome: String,
    },
    Tool {
        name: String,
        arguments: Value,
        ok: bool,
        result: Value,
    },
    Recovery {
        number: usize,
        recovery: String,
        details: Value,
    },
    Final {
        answer: String,
    },
    Failed {
        error: String,
    },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunError {
    InvalidInput,
    InvalidModelResponse,
    Model(String),
    ModelTimeout,
    Guard(String),
    Cancelled,
}

#[derive(Debug)]
pub struct Outcome {
    pub answer: String,
    pub rounds: usize,
    pub messages: Vec<Message>,
}

pub struct Engine<M: Model> {
    model: M,
    registry: Registry,
    model_timeout: Duration,
    failure_limit: usize,
    progress_limit: usize,
    inline_tool_chars: usize,
}

impl<M: Model> Engine<M> {
    pub fn new(model: M, registry: Registry, model_timeout: Duration) -> Result<Self, String> {
        if model_timeout.is_zero() {
            return Err("model timeout must be positive".into());
        }
        Ok(Self {
            model,
            registry,
            model_timeout,
            failure_limit: 5,
            progress_limit: 5,
            inline_tool_chars: 8000,
        })
    }

    pub fn with_guards(
        mut self,
        failure_limit: usize,
        progress_limit: usize,
    ) -> Result<Self, String> {
        if failure_limit == 0 || progress_limit == 0 {
            return Err("guard limits must be positive".into());
        }
        self.failure_limit = failure_limit;
        self.progress_limit = progress_limit;
        Ok(self)
    }

    pub fn with_tool_result_limit(mut self, chars: usize) -> Result<Self, String> {
        tool_results::Results::new(chars)?;
        self.inline_tool_chars = chars;
        Ok(self)
    }

    pub async fn run(
        &mut self,
        prompt: &str,
        cancellation: &CancellationToken,
        events: &mpsc::Sender<Event>,
    ) -> Result<Outcome, RunError> {
        self.run_with_history(prompt, &[], cancellation, events)
            .await
    }

    /// Start one run using a bounded, authenticated snapshot of prior chat.
    /// Tool events are intentionally not persisted as conversation history.
    pub async fn run_with_history(
        &mut self,
        prompt: &str,
        prior: &[Message],
        cancellation: &CancellationToken,
        events: &mpsc::Sender<Event>,
    ) -> Result<Outcome, RunError> {
        if prompt.trim().is_empty()
            || prior
                .iter()
                .any(|m| m.role == Role::Tool || m.content.trim().is_empty())
        {
            return self.finish_error(RunError::InvalidInput, events).await;
        }
        self.registry.take("tool_result_read");
        let evidence = Arc::new(std::sync::Mutex::new(
            tool_results::Results::new(self.inline_tool_chars).expect("validated inline limit"),
        ));
        if !self.registry.tools.is_empty() {
            tool_results::register(&mut self.registry, &evidence)
                .expect("built-in evidence tool schema");
        }
        let mut messages = prior.to_vec();
        messages.push(Message {
            role: Role::User,
            content: prompt.into(),
        });
        let mut audit_messages = messages.clone();
        let mut enabled = BTreeSet::new();
        let mut invoked = BTreeSet::new();
        let mut rounds = 0;
        let mut activation_completion_retries = 0usize;
        let mut terminal_called = false;
        let mut last_failure: Option<(String, String)> = None;
        let mut failure_streak = 0usize;
        let mut last_round = None;
        let mut identical_rounds = 0usize;
        emit(events, Event::Started).await;
        loop {
            if cancellation.is_cancelled() {
                return self.finish_error(RunError::Cancelled, events).await;
            }
            rounds += 1;
            let callable_this_round = enabled.clone();
            // JSON Schema forbids enum=[]. A tool-free run has no activation
            // capability to advertise, rather than an invalid empty catalog.
            let mut schemas = if self.registry.tools.is_empty() || terminal_called {
                Vec::new()
            } else {
                vec![manual_schema(&self.registry)]
            };
            schemas.extend(
                enabled
                    .iter()
                    .filter(|_| !terminal_called)
                    .filter_map(|name| self.registry.tools.get(name).map(|t| t.schema.clone())),
            );
            emit(
                events,
                Event::Round {
                    number: rounds,
                    callable: schemas.iter().map(|t| t.name.clone()).collect(),
                },
            )
            .await;

            let model_started = Instant::now();
            let step = tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(RunError::Cancelled),
                result = timeout(self.model_timeout, self.model.next(&messages, &schemas)) => {
                    match result {
                        Ok(Ok(step)) => Ok(step),
                        Ok(Err(error)) => Err(RunError::Model(error)),
                        Err(_) => Err(RunError::ModelTimeout),
                    }
                }
            };
            let step = match step {
                Ok(step) => step,
                Err(error) => {
                    emit(
                        events,
                        Event::ModelCompleted {
                            number: rounds,
                            elapsed_ms: model_started.elapsed().as_millis() as u64,
                            outcome: match &error {
                                RunError::ModelTimeout => "timeout",
                                RunError::Cancelled => "cancelled",
                                _ => "error",
                            }
                            .into(),
                        },
                    )
                    .await;
                    return self.finish_error(error, events).await;
                }
            };
            emit(
                events,
                Event::ModelCompleted {
                    number: rounds,
                    elapsed_ms: model_started.elapsed().as_millis() as u64,
                    outcome: match &step {
                        ModelStep::Final(_) => "final",
                        ModelStep::Calls(_) => "tool_calls",
                        ModelStep::Interrupted(_) => "interrupted",
                    }
                    .into(),
                },
            )
            .await;
            if cancellation.is_cancelled() {
                return self.finish_error(RunError::Cancelled, events).await;
            }
            match step {
                ModelStep::Final(answer) => {
                    if answer.trim().is_empty() {
                        return self
                            .finish_error(RunError::InvalidModelResponse, events)
                            .await;
                    }
                    let pending: Vec<_> = enabled
                        .intersection(&self.registry.invocation_required)
                        .filter(|name| !invoked.contains(*name))
                        .cloned()
                        .collect();
                    if !pending.is_empty() {
                        if activation_completion_retries >= 1 {
                            return self
                                .finish_error(
                                    RunError::Guard(format!(
                                        "activated required tools were never invoked: {}",
                                        pending.join(", ")
                                    )),
                                    events,
                                )
                                .await;
                        }
                        activation_completion_retries += 1;
                        let recovery = self.model.recover(&format!(
                            "Your latest final answer was rejected because these activated side-effecting tools were never invoked: {}. tool_manual only exposes schemas and does not perform an operation. Call the actual tool now. If it fails, report the observed failure; never claim success without its receipt.",
                            pending.join(", ")
                        ));
                        if let Err(error) = recovery {
                            return self.finish_error(RunError::Model(error), events).await;
                        }
                        emit(
                            events,
                            Event::Recovery {
                                number: rounds,
                                recovery: "required_tool_not_invoked".into(),
                                details: json!({"pending_tools":pending}),
                            },
                        )
                        .await;
                        continue;
                    }
                    messages.push(Message {
                        role: Role::Assistant,
                        content: answer.clone(),
                    });
                    audit_messages.push(Message {
                        role: Role::Assistant,
                        content: answer.clone(),
                    });
                    emit(
                        events,
                        Event::Final {
                            answer: answer.clone(),
                        },
                    )
                    .await;
                    return Ok(Outcome {
                        answer,
                        rounds,
                        messages: audit_messages,
                    });
                }
                ModelStep::Interrupted(ModelInterruption::RepeatedReasoning(diagnostic)) => {
                    if let Err(error) = self.model.recover(
                        "[REASONING_LOOP_DETECTED] The previous model request was interrupted after deterministic character-pattern repetition with no answer or executable tool call. Its incomplete reasoning and tool fragments were discarded. Preserve completed tool results, do not treat the interrupted draft as evidence, and continue without repeating the same reasoning path. Use the existing evidence to answer, call a needed tool, or state the limitation.",
                    ) {
                        return self.finish_error(RunError::Model(error), events).await;
                    }
                    emit(
                        events,
                        Event::Recovery {
                            number: rounds,
                            recovery: "reasoning_loop_interrupted".into(),
                            details: serde_json::to_value(diagnostic)
                                .expect("serializable reasoning diagnostic"),
                        },
                    )
                    .await;
                    continue;
                }
                ModelStep::Calls(calls) => {
                    if calls.is_empty() {
                        return self
                            .finish_error(RunError::InvalidModelResponse, events)
                            .await;
                    }
                    let mut observations = Vec::new();
                    for call in calls {
                        if terminal_called {
                            return self.finish_error(RunError::Guard("a terminal lifecycle operation must be followed only by the final answer".into()),events).await;
                        }
                        if cancellation.is_cancelled() {
                            return self.finish_error(RunError::Cancelled, events).await;
                        }
                        let arguments = call.arguments.clone();
                        let fingerprint =
                            json!({"name":call.name,"arguments":arguments}).to_string();
                        if last_failure
                            .as_ref()
                            .is_some_and(|(call, _)| call == &fingerprint)
                            && failure_streak >= self.failure_limit
                        {
                            return self.finish_error(RunError::Guard("same tool call repeatedly failed; refusing unchanged execution".into()),events).await;
                        }
                        let name = call.name;
                        let result = if name == "tool_manual" {
                            activate(&self.registry, &mut enabled, &call.arguments)
                        } else if !callable_this_round.contains(&name) {
                            Err(format!("tool not activated: {name}"))
                        } else if let Some(tool) = self.registry.tools.get(&name) {
                            invoked.insert(name.clone());
                            if self.registry.invocation_required.contains(&name) {
                                activation_completion_retries = 0;
                            }
                            match validate_arguments(&tool.schema.parameters, &call.arguments) {
                                Err(e) => Err(e),
                                Ok(()) => {
                                    tokio::select! {
                                        biased;
                                        _ = cancellation.cancelled() => {
                                            return self.finish_error(RunError::Cancelled, events).await;
                                        }
                                        res = timeout(tool.timeout, (tool.invoke)(call.arguments)) => {
                                            match res {
                                                Ok(result) => result,
                                                Err(_) => Err(format!("tool timed out: {name}")),
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            Err(format!("unknown tool: {name}"))
                        };
                        let (ok, value) = match result {
                            Ok(value) => (true, value),
                            Err(reason) => (false, json!({"error":reason})),
                        };
                        if ok && self.registry.terminal.contains(&name) {
                            terminal_called = true;
                        }
                        let observation =
                            json!({"call":fingerprint,"ok":ok,"result":value}).to_string();
                        observations.push(observation);
                        if ok {
                            last_failure = None;
                            failure_streak = 0;
                        } else {
                            let key = (fingerprint, value.to_string());
                            if last_failure.as_ref() == Some(&key) {
                                failure_streak += 1;
                            } else {
                                failure_streak = 1;
                                last_failure = Some(key);
                            }
                        }
                        let model_value = if name == "tool_result_read" {
                            Ok(value.clone())
                        } else {
                            evidence.lock().expect("evidence lock").view(&value)
                        };
                        let model_value = match model_value {
                            Ok(v) => v,
                            Err(reason) => {
                                return self.finish_error(RunError::Guard(reason), events).await
                            }
                        };
                        audit_messages.push(Message {
                            role: Role::Tool,
                            content: json!({"name":name,"ok":ok,"result":value}).to_string(),
                        });
                        messages.push(Message {
                            role: Role::Tool,
                            content: json!({"name":name,"ok":ok,"result":model_value}).to_string(),
                        });
                        emit(
                            events,
                            Event::Tool {
                                name,
                                arguments,
                                ok,
                                result: value,
                            },
                        )
                        .await;
                    }
                    if last_round.as_ref() == Some(&observations) {
                        identical_rounds += 1;
                    } else {
                        last_round = Some(observations);
                        identical_rounds = 1;
                    }
                    if identical_rounds > self.progress_limit {
                        return self
                            .finish_error(
                                RunError::Guard(
                                    "consecutive tool rounds made no structural progress".into(),
                                ),
                                events,
                            )
                            .await;
                    }
                }
            }
        }
    }

    async fn finish_error<T>(
        &self,
        error: RunError,
        events: &mpsc::Sender<Event>,
    ) -> Result<T, RunError> {
        match &error {
            RunError::Cancelled => emit(events, Event::Cancelled).await,
            other => {
                emit(
                    events,
                    Event::Failed {
                        error: format!("{other:?}"),
                    },
                )
                .await
            }
        }
        Err(error)
    }
}

async fn emit(channel: &mpsc::Sender<Event>, event: Event) {
    // Closed listeners must not turn a successful run into a false error.
    // Bounded channel provides backpressure while a listener is active.
    let _ = channel.send(event).await;
}

fn manual_schema(registry: &Registry) -> ToolSchema {
    ToolSchema {
        name: "tool_manual".into(),
        description: "Activate tools by their exact registered names".into(),
        parameters: json!({
            "type":"object",
            "properties":{"tools":{"type":"array","minItems":1,"items":{"type":"string","enum":registry.names()}}},
            "required":["tools"], "additionalProperties":false
        }),
    }
}

fn activate(
    registry: &Registry,
    enabled: &mut BTreeSet<String>,
    args: &Value,
) -> Result<Value, String> {
    if registry.tools.is_empty() {
        return Err("no tools are registered".into());
    }
    let schema = manual_schema(registry);
    validate_arguments(&schema.parameters, args)?;
    let selected = args
        .get("tools")
        .and_then(Value::as_array)
        .ok_or("tools must be an array")?;
    if selected.is_empty() {
        return Err("at least one tool is required".into());
    }
    let names: Vec<&str> = selected.iter().map(|v| v.as_str().unwrap_or("")).collect();
    if let Some(name) = names
        .iter()
        .find(|name| !registry.tools.contains_key(**name))
    {
        return Err(format!("unknown tool: {name}"));
    }
    enabled.extend(names.into_iter().map(str::to_string));
    Ok(json!({"activated":true}))
}

/// Validate the complete JSON Schema contract without network/file ref retrieval.
fn compiled_schema(schema: &Value) -> Result<jsonschema::Validator, String> {
    if schema.get("type") != Some(&json!("object"))
        || !schema.get("properties").is_some_and(Value::is_object)
    {
        return Err("tool schema requires an object root and properties".into());
    }
    jsonschema::validator_for(schema).map_err(|e| format!("invalid tool schema: {e}"))
}
fn validate_schema(schema: &Value) -> Result<(), String> {
    compiled_schema(schema).map(|_| ())
}
pub fn validate_arguments(schema: &Value, args: &Value) -> Result<(), String> {
    let validator = compiled_schema(schema)?;
    if let Some(error) = validator.iter_errors(args).next() {
        return Err(format!(
            "invalid tool arguments at {}: {}",
            error.instance_path(),
            error
        ));
    }
    Ok(())
}

pub mod native_browser;
