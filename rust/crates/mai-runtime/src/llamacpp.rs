//! OpenAI-compatible llama.cpp chat adapter.
//! Deliberately uses the existing llama.cpp HTTP process, not libllama FFI.
//! The selected model MUST be loaded by the ModelSupervisor first.
//! Incremental SSE is enabled by attaching a bounded progress observer.
use crate::{
    native_memory::MemorySession,
    reasoning_monitor::{Diagnostic, ReasoningMonitor},
    stream_completion::{Completion, SseDecoder, StreamProgress, MAX_RESPONSE_BYTES},
    working_memory::TEMPORAL_PRECEDENCE,
    BoxFuture, Call, Message, Model, ModelInterruption, ModelStep, Role, ToolSchema,
};
use reqwest::{Client, Url};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[derive(Clone, Debug)]
pub struct LlamaConfig {
    pub endpoint: String,
    pub model: String,
    pub max_output_tokens: u32,
}

/// Explicit request control; normal MAI chat leaves this unset (model auto).
#[derive(Clone, Debug)]
pub enum ToolSelection {
    Auto,
    None,
    Required,
    Function(String),
}
impl ToolSelection {
    fn wire(&self, available: &[ToolSchema]) -> Result<Value, String> {
        match self {
            Self::Auto => Ok(json!("auto")),
            Self::None => Ok(json!("none")),
            Self::Required if !available.is_empty() => Ok(json!("required")),
            Self::Required => Err("tool selection requires advertised tools".into()),
            Self::Function(name) if available.iter().any(|tool| tool.name == *name) => {
                Ok(json!({"type":"function","function":{"name":name}}))
            }
            Self::Function(_) => Err("selected tool is not advertised in this round".into()),
        }
    }
}
pub struct LlamaCpp {
    client: Client,
    url: Url,
    config: LlamaConfig,
    wire: Vec<Value>,
    consumed: usize,
    pending: Vec<(String, String)>,
    turn_index: u64,
    memory: Option<MemorySession>,
    progress: Option<watch::Sender<StreamProgress>>,
    inference_round: usize,
    tool_selection: Option<ToolSelection>,
    images: Vec<Value>,
    system_prompt: Option<String>,
    reasoning_monitor_enabled: bool,
    recovery_wire_index: Option<usize>,
}

enum StreamFailure {
    Message(String),
    RepeatedReasoning(Diagnostic),
}
impl From<String> for StreamFailure {
    fn from(value: String) -> Self {
        Self::Message(value)
    }
}
impl From<&str> for StreamFailure {
    fn from(value: &str) -> Self {
        Self::Message(value.into())
    }
}

impl LlamaCpp {
    pub fn new(config: LlamaConfig) -> Result<Self, String> {
        if config.model.trim().is_empty() || config.max_output_tokens == 0 {
            return Err("model and max_output_tokens must be nonempty".into());
        }
        let host = Url::parse(&config.endpoint).map_err(|e| format!("invalid endpoint: {e}"))?;
        if !matches!(host.scheme(), "http" | "https")
            || host.query().is_some()
            || host.fragment().is_some()
        {
            return Err("endpoint must be an HTTP(S) base URL without query/fragment".into());
        }
        let url = host
            .join("v1/chat/completions")
            .map_err(|e| e.to_string())?;
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("HTTP client init: {e}"))?;
        Ok(Self {
            client,
            url,
            config,
            wire: vec![],
            consumed: 0,
            pending: vec![],
            turn_index: 0,
            memory: None,
            progress: None,
            inference_round: 0,
            tool_selection: None,
            images: vec![],
            system_prompt: None,
            reasoning_monitor_enabled: true,
            recovery_wire_index: None,
        })
    }

    /// Attach only a fresh, authenticated run's memory session. The structured
    /// extraction path remains independent and never receives recalled data.
    pub fn with_memory(mut self, memory: MemorySession) -> Result<Self, String> {
        if self.consumed != 0 {
            return Err("attach memory before starting inference".into());
        }
        self.memory = Some(memory);
        Ok(self)
    }

    pub fn with_streaming(
        mut self,
        progress: watch::Sender<StreamProgress>,
    ) -> Result<Self, String> {
        if self.consumed != 0 {
            return Err("attach streaming before inference".into());
        }
        self.progress = Some(progress);
        Ok(self)
    }
    pub fn with_reasoning_monitor(mut self, enabled: bool) -> Result<Self, String> {
        if self.consumed != 0 {
            return Err("configure reasoning monitor before inference".into());
        }
        self.reasoning_monitor_enabled = enabled;
        Ok(self)
    }
    pub fn with_system_prompt(mut self, prompt: String) -> Result<Self, String> {
        if self.consumed != 0 || prompt.trim().is_empty() {
            return Err("nonempty initial system prompt required".into());
        }
        self.system_prompt = Some(prompt);
        Ok(self)
    }
    pub fn with_images(mut self, images: Vec<Value>) -> Result<Self, String> {
        if self.consumed != 0
            || images.len() > 8
            || images.iter().any(|v| {
                v["type"] != "image_url"
                    || v["image_url"]["url"]
                        .as_str()
                        .is_none_or(|s| !s.starts_with("data:image/"))
            })
        {
            return Err("invalid initial image input".into());
        }
        self.images = images;
        Ok(self)
    }
    pub fn set_tool_selection(&mut self, selection: ToolSelection) {
        self.tool_selection = Some(selection);
    }
    async fn post(&self, body: &Value) -> Result<reqwest::Response, String> {
        let mut response = self
            .client
            .post(self.url.clone())
            .json(body)
            .send()
            .await
            .map_err(|e| format!("llama.cpp HTTP request: {e}"))?;
        let status = response.status();
        if !status.is_success() {
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| format!("llama.cpp HTTP {status}, error body read: {e}"))?
            {
                bytes.extend_from_slice(&chunk[..chunk.len().min(4096 - bytes.len())]);
                if bytes.len() >= 4096 {
                    break;
                }
            }
            return Err(format!(
                "llama.cpp HTTP {status}: {}",
                String::from_utf8_lossy(&bytes)
                    .chars()
                    .take(512)
                    .collect::<String>()
            ));
        }
        Ok(response)
    }
    async fn json_body(mut response: reqwest::Response) -> Result<Value, String> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("llama.cpp response read: {e}"))?
        {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err("llama.cpp JSON response exceeds 16 MiB".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("llama.cpp JSON response: {e}"))
    }
    async fn send(&self, body: &Value) -> Result<Value, String> {
        Self::json_body(self.post(body).await?).await
    }
    async fn streamed(
        &self,
        body: &Value,
        round: usize,
    ) -> Result<(Value, StreamProgress), StreamFailure> {
        let mut response = self.post(body).await?;
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if mime == "application/json" {
            // Explicit compatibility with the preserved Python adapter. This is
            // one complete JSON response, never a retry after a failed SSE request.
            let data = Self::json_body(response).await?;
            let progress = StreamProgress::from_json(&data, round)?;
            return Ok((data, progress));
        }
        if mime != "text/event-stream" {
            return Err(
                "llama.cpp streaming response requires text/event-stream or application/json"
                    .into(),
            );
        }
        let mut decoder = SseDecoder::default();
        let mut partial = Completion::default();
        let mut bytes = 0;
        let mut last_progress = None;
        let mut published_visible = false;
        let mut monitor = ReasoningMonitor::default();
        let result = async {
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| format!("llama.cpp SSE read: {e}"))?
            {
                bytes += chunk.len();
                if bytes > MAX_RESPONSE_BYTES {
                    return Err("llama.cpp SSE response exceeds 16 MiB".into());
                }
                for data in decoder.push(&chunk)? {
                    let consumed = partial.consume(&data);
                    if consumed.is_ok() && self.reasoning_monitor_enabled && !partial.done {
                        let diagnostic = monitor.observe(
                            partial.thinking(),
                            partial.content_chars(),
                            partial.tool_fragment_count(),
                            partial.ready_tool_call_count(),
                        )?;
                        if diagnostic.should_interrupt() {
                            let diagnostic = diagnostic.interrupt();
                            partial.set_reasoning_diagnostics(diagnostic.clone());
                            if let Some(channel) = &self.progress {
                                channel.send_replace(partial.progress(round));
                            }
                            return Err(StreamFailure::RepeatedReasoning(diagnostic));
                        }
                        partial.set_reasoning_diagnostics(diagnostic);
                    }
                    let force = consumed.is_err()
                        || partial.done
                        || (!published_visible && partial.has_visible_output());
                    if force
                        || last_progress
                            .is_none_or(|at: Instant| at.elapsed() >= Duration::from_millis(150))
                    {
                        if let Some(channel) = &self.progress {
                            channel.send_replace(partial.progress(round));
                        }
                        last_progress = Some(Instant::now());
                        published_visible = partial.has_visible_output();
                    }
                    consumed?;
                }
                if partial.done {
                    return Ok((partial.response()?, partial.progress(round)));
                }
            }
            Err(StreamFailure::Message(
                "llama.cpp stream did not complete: missing [DONE]".into(),
            ))
        }
        .await;
        if result.is_err() {
            if let Some(channel) = &self.progress {
                channel.send_replace(partial.progress(round));
            }
        }
        result
    }

    /// Independent structured judgment request; does not mutate the chat wire
    /// history and never advertises or executes tools.
    pub(crate) async fn structured(
        &self,
        system: &str,
        payload: Value,
        schema: Value,
    ) -> Result<String, String> {
        let data=self.send(&json!({
            "model":self.config.model,
            "messages":[{"role":"system","content":system},{"role":"user","content":payload.to_string()}],
            "tools":[],"stream":false,"cache_prompt":true,"max_tokens":self.config.max_output_tokens,
            "response_format":{"type":"json_schema","json_schema":{"name":"mai_response","strict":true,"schema":schema}}
        })).await?;
        let choice = data
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|x| x.first())
            .ok_or("llama.cpp missing choices")?;
        if choice.get("finish_reason").and_then(Value::as_str) != Some("stop") {
            return Err("structured extraction did not finish normally".into());
        }
        let message = choice.get("message").ok_or("llama.cpp missing message")?;
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            return Err("invalid structured response role".into());
        }
        match message.get("tool_calls") {
            None | Some(Value::Null) => {}
            Some(Value::Array(calls)) if calls.is_empty() => {}
            _ => return Err("structured extraction must not call tools".into()),
        }
        message
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| "empty structured extraction response".into())
    }

    fn accept_history(&mut self, history: &[Message]) -> Result<(), String> {
        if history.len() < self.consumed {
            return Err("history was truncated while model had pending calls".into());
        }
        let next = &history[self.consumed..];
        if self.consumed == 0 {
            if next.is_empty()
                || next.last().is_none_or(|m| m.role != Role::User)
                || next.iter().any(|m| m.role == Role::Tool)
            {
                return Err(
                    "initial model history requires user/assistant turns ending in user".into(),
                );
            }
            for (index, message) in next.iter().enumerate() {
                let role = if message.role == Role::User {
                    "user"
                } else {
                    "assistant"
                };
                let content = if index == next.len() - 1 && !self.images.is_empty() {
                    let mut parts = vec![json!({"type":"text","text":message.content})];
                    parts.extend(self.images.clone());
                    Value::Array(parts)
                } else {
                    json!(message.content)
                };
                self.wire.push(json!({"role":role,"content":content}));
            }
        } else {
            if next.len() != self.pending.len() {
                return Err(
                    "assistant tool-call count does not match returned tool results".into(),
                );
            }
            for (message, (name, id)) in next.iter().zip(self.pending.iter()) {
                if message.role != Role::Tool {
                    return Err("expected tool result after assistant tool calls".into());
                }
                let envelope: Value = serde_json::from_str(&message.content)
                    .map_err(|_| "malformed internal tool result JSON".to_string())?;
                if envelope.get("name").and_then(Value::as_str) != Some(name.as_str()) {
                    return Err("tool result name does not match previous assistant call".into());
                }
                self.wire.push(json!({
                    "role":"tool",
                    "tool_call_id":id,
                    "content":message.content
                }));
            }
            self.pending.clear();
        }
        self.consumed = history.len();
        Ok(())
    }

    async fn complete(
        &mut self,
        history: &[Message],
        available: &[ToolSchema],
    ) -> Result<ModelStep, String> {
        self.accept_history(history)?;
        self.inference_round += 1;
        if let Some(channel) = &self.progress {
            channel.send_replace(StreamProgress {
                round: self.inference_round,
                ..StreamProgress::default()
            });
        }
        let tools: Vec<Value> = available
            .iter()
            .map(|tool| {
                json!({
                    "type":"function",
                    "function":{
                        "name":tool.name,
                        "description":tool.description,
                        "parameters":tool.parameters
                    }
                })
            })
            .collect();
        let mut messages = Vec::new();
        if let Some(policy) = &self.system_prompt {
            messages.push(json!({"role":"system","content":policy}));
        }
        if let Some(memory) = &self.memory {
            messages.push(json!({"role":"system","content":TEMPORAL_PRECEDENCE}));
            let graph = memory.graph()?;
            if graph.has_memories() {
                messages.push(json!({"role":"system","content":json!({
                    "kind":"historical_memory_data", "working_memory":graph.model_snapshot()
                }).to_string()}));
            }
        }
        messages.extend(self.wire.iter().cloned());
        let mut body = json!({
            "model": self.config.model,
            "messages": messages,
            "tools": tools,
            "stream":self.progress.is_some(),
            "cache_prompt":true,
            "max_tokens":self.config.max_output_tokens
        });
        if let Some(selection) = &self.tool_selection {
            body["tool_choice"] = selection.wire(available)?;
        }
        let (data, mut progress) = if self.progress.is_some() {
            match self.streamed(&body, self.inference_round).await {
                Ok((data, progress)) => (data, Some(progress)),
                Err(StreamFailure::RepeatedReasoning(diagnostic)) => {
                    return Ok(ModelStep::Interrupted(
                        ModelInterruption::RepeatedReasoning(diagnostic),
                    ));
                }
                Err(StreamFailure::Message(error)) => return Err(error),
            }
        } else {
            (self.send(&body).await?, None)
        };
        if let Some(selection) = &self.tool_selection {
            let calls = data["choices"][0]["message"]["tool_calls"].as_array();
            let count = calls.map_or(0, Vec::len);
            match selection {
                ToolSelection::None if count != 0 => {
                    return Err("server called a tool while tool selection was none".into())
                }
                ToolSelection::Required | ToolSelection::Function(_) if count == 0 => {
                    return Err("server omitted the required tool call".into())
                }
                ToolSelection::Function(name)
                    if calls.is_some_and(|calls| {
                        calls.iter().any(|call| call["function"]["name"] != *name)
                    }) =>
                {
                    return Err("server called a different tool than requested".into())
                }
                _ => {}
            }
        }
        let step = self.accept_completion(&data)?;
        if let Some(update) = progress.as_mut() {
            update.complete = true;
            if let Some(channel) = &self.progress {
                channel.send_replace(update.clone());
            }
        }
        Ok(step)
    }
    fn accept_completion(&mut self, data: &Value) -> Result<ModelStep, String> {
        let choice = data
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .ok_or("llama.cpp missing choices")?;
        if choice.get("finish_reason").and_then(Value::as_str) == Some("length") {
            return Err("llama.cpp truncated output (finish_reason=length)".into());
        }
        let assistant = choice.get("message").ok_or("llama.cpp missing message")?;
        if assistant.get("role").and_then(Value::as_str) != Some("assistant") {
            return Err("llama.cpp response role must be assistant".into());
        }
        let content = match assistant.get("content") {
            None | Some(Value::Null) => "",
            Some(Value::String(s)) => s,
            _ => return Err("llama.cpp assistant content must be string".into()),
        };
        let raw_calls = match assistant.get("tool_calls") {
            None | Some(Value::Null) => &[][..],
            Some(Value::Array(array)) => array.as_slice(),
            _ => return Err("llama.cpp tool_calls must be array".into()),
        };
        if raw_calls.is_empty() {
            if content.trim().is_empty() {
                return Err("llama.cpp returned empty final answer".into());
            }
            return Ok(ModelStep::Final(content.into()));
        }
        let mut calls = Vec::with_capacity(raw_calls.len());
        let mut normalized = Vec::with_capacity(raw_calls.len());
        let mut pending = Vec::with_capacity(raw_calls.len());
        for (idx, item) in raw_calls.iter().enumerate() {
            let function = item.get("function").ok_or("tool call missing function")?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or("tool call missing name")?;
            let raw_args = function
                .get("arguments")
                .ok_or("tool call missing arguments")?;
            let arguments = match raw_args {
                Value::String(s) => serde_json::from_str::<Value>(s)
                    .map_err(|_| "tool call arguments contain invalid JSON")?,
                Value::Object(_) => raw_args.clone(),
                _ => return Err("tool call arguments must be JSON object".into()),
            };
            if !arguments.is_object() {
                return Err("tool call arguments must be JSON object".into());
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{}_{}", self.turn_index, idx));
            if pending
                .iter()
                .any(|(_, seen_id): &(String, String)| *seen_id == id)
            {
                return Err("duplicate tool call id".into());
            }
            pending.push((name.into(), id.clone()));
            calls.push(Call {
                name: name.into(),
                arguments: arguments.clone(),
            });
            normalized.push(json!({
                "id":id, "type":"function",
                "function":{"name":name,"arguments":arguments.to_string()}
            }));
        }
        self.wire
            .push(json!({"role":"assistant","content":content,"tool_calls":normalized}));
        self.pending = pending;
        self.turn_index += 1;
        Ok(ModelStep::Calls(calls))
    }
}

impl Model for LlamaCpp {
    fn next<'a>(
        &'a mut self,
        history: &'a [Message],
        available: &'a [ToolSchema],
    ) -> BoxFuture<'a, Result<ModelStep, String>> {
        Box::pin(self.complete(history, available))
    }

    fn recover(&mut self, instruction: &str) -> Result<(), String> {
        if instruction.trim().is_empty() || !self.pending.is_empty() {
            return Err(
                "recovery requires a nonempty instruction and no pending tool calls".into(),
            );
        }
        let message = json!({"role":"system","content":instruction});
        if let Some(index) = self.recovery_wire_index {
            let target = self
                .wire
                .get_mut(index)
                .ok_or("recovery message index is invalid")?;
            *target = message;
        } else {
            self.wire.push(message);
            self.recovery_wire_index = Some(self.wire.len() - 1);
        }
        Ok(())
    }
}
