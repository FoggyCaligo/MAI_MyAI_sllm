//! Incremental llama.cpp SSE assembly. Partial output is never executable.
use crate::reasoning_monitor::Diagnostic;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(crate) const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const PREVIEW_CHARS: usize = 8192;

#[derive(Clone, Debug, Default, Serialize)]
pub struct StreamProgress {
    pub round: usize,
    pub chunks: usize,
    pub thinking: String,
    pub content: String,
    pub finish_reason: Option<String>,
    pub complete: bool,
    pub tool_call_fragments: usize,
    pub thinking_truncated: bool,
    pub content_truncated: bool,
    pub reasoning_diagnostics: Option<Diagnostic>,
}
impl StreamProgress {
    pub fn ui_snapshot(&self) -> Value {
        json!({"round":self.round,"chunks":self.chunks,"content":self.content,
            "finish_reason":self.finish_reason,"complete":self.complete,
            "tool_call_fragments":self.tool_call_fragments,"reasoning_diagnostics":self.reasoning_diagnostics,
            "thinking_truncated":self.thinking_truncated,"content_truncated":self.content_truncated})
    }
    pub(crate) fn from_json(data: &Value, round: usize) -> Result<Self, String> {
        let message = &data["choices"][0]["message"];
        let thinking = optional_text(message, "reasoning_content")?.unwrap_or("");
        let content = optional_text(message, "content")?.unwrap_or("");
        let (thinking, thinking_truncated) = preview(thinking);
        let (content, content_truncated) = preview(content);
        Ok(Self {
            round,
            thinking,
            content,
            thinking_truncated,
            content_truncated,
            finish_reason: optional_text(&data["choices"][0], "finish_reason")?.map(str::to_string),
            tool_call_fragments: message["tool_calls"].as_array().map_or(0, Vec::len),
            ..Self::default()
        })
    }
}
fn preview(text: &str) -> (String, bool) {
    let start = text
        .char_indices()
        .rev()
        .nth(PREVIEW_CHARS - 1)
        .map_or(0, |(i, _)| i);
    (text[start..].to_string(), start != 0)
}
fn optional_text<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        _ => Err(format!("llama.cpp streaming {key} must be text")),
    }
}

/// UTF-8 is decoded only after an entire SSE event, so HTTP chunks can split
/// a Korean character or CRLF pair without corrupting the payload.
#[derive(Default)]
pub(crate) struct SseDecoder {
    line: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
    after_cr: bool,
    started: bool,
}
impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, String> {
        let mut events = Vec::new();
        for &byte in bytes {
            if self.after_cr {
                self.after_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            if byte == b'\r' || byte == b'\n' {
                self.after_cr = byte == b'\r';
                self.line(&mut events)?;
            } else {
                if self.line.len() + self.data.len() >= MAX_EVENT_BYTES {
                    return Err("llama.cpp SSE event exceeds 1 MiB".into());
                }
                self.line.push(byte);
            }
        }
        Ok(events)
    }
    fn line(&mut self, events: &mut Vec<String>) -> Result<(), String> {
        let mut line = std::mem::take(&mut self.line);
        if !self.started {
            self.started = true;
            if line.starts_with(&[0xef, 0xbb, 0xbf]) {
                line.drain(..3);
            }
        }
        if line.is_empty() {
            if self.has_data {
                self.data.pop(); // trailing newline added to the last data field
                let data = String::from_utf8(std::mem::take(&mut self.data))
                    .map_err(|_| "llama.cpp SSE payload is not UTF-8")?;
                events.push(data);
                self.has_data = false;
            }
        } else if line == b"data" || line.starts_with(b"data:") {
            let mut value = if line.len() == 4 { &[][..] } else { &line[5..] };
            if value.first() == Some(&b' ') {
                value = &value[1..];
            }
            if self.data.len() + value.len() + 1 > MAX_EVENT_BYTES {
                return Err("llama.cpp SSE event exceeds 1 MiB".into());
            }
            self.data.extend_from_slice(value);
            self.data.push(b'\n');
            self.has_data = true;
        }
        // SSE comment, event, id and retry fields do not contain model deltas.
        Ok(())
    }
}
#[derive(Default)]
struct ToolParts {
    id: String,
    name: String,
    arguments: String,
}
#[derive(Default)]
pub(crate) struct Completion {
    thinking: String,
    content: String,
    tools: BTreeMap<usize, ToolParts>,
    finish: Option<String>,
    pub done: bool,
    chunks: usize,
    bytes: usize,
    reasoning_diagnostics: Option<Diagnostic>,
}
impl Completion {
    pub fn consume(&mut self, data: &str) -> Result<(), String> {
        if self.done {
            return Err("llama.cpp data after stream completion".into());
        }
        if data == "[DONE]" {
            if self.finish.is_none() {
                return Err("llama.cpp stream ended without finish_reason".into());
            }
            self.done = true;
            return Ok(());
        }
        let chunk: Value =
            serde_json::from_str(data).map_err(|e| format!("llama.cpp invalid SSE JSON: {e}"))?;
        if let Some(error) = chunk.get("error") {
            return Err(format!("llama.cpp stream error: {error}"));
        }
        let choices = chunk["choices"]
            .as_array()
            .ok_or("llama.cpp streaming choices must be an array")?;
        if choices.is_empty() {
            return Ok(());
        } // Usage-only trailer.
        if choices.len() != 1
            || !choices[0].is_object()
            || choices[0].get("index").is_some_and(|v| v != &json!(0))
        {
            return Err("llama.cpp stream requires one choice with index 0".into());
        }
        if self.finish.is_some() {
            return Err("llama.cpp model delta after finish_reason".into());
        }
        let choice = &choices[0];
        let delta = &choice["delta"];
        if !delta.is_object() {
            return Err("llama.cpp streaming delta must be an object".into());
        }
        if delta.get("role").is_some_and(|v| v != "assistant") {
            return Err("llama.cpp streaming role must be assistant".into());
        }
        append(
            &mut self.thinking,
            optional_text(delta, "reasoning_content")?,
            &mut self.bytes,
        )?;
        append(
            &mut self.content,
            optional_text(delta, "content")?,
            &mut self.bytes,
        )?;
        if let Some(calls) = delta.get("tool_calls") {
            for call in calls
                .as_array()
                .ok_or("llama.cpp streaming tool_calls must be an array")?
            {
                let index = call["index"]
                    .as_u64()
                    .filter(|i| *i < 128)
                    .ok_or("llama.cpp streaming tool index must be 0..127")?
                    as usize;
                if call.get("type").is_some_and(|v| v != "function") {
                    return Err("llama.cpp streaming tool type must be function".into());
                }
                let parts = self.tools.entry(index).or_default();
                append(&mut parts.id, optional_text(call, "id")?, &mut self.bytes)?;
                if let Some(function) = call.get("function") {
                    if !function.is_object() {
                        return Err("llama.cpp streaming function must be an object".into());
                    }
                    append(
                        &mut parts.name,
                        optional_text(function, "name")?,
                        &mut self.bytes,
                    )?;
                    append(
                        &mut parts.arguments,
                        optional_text(function, "arguments")?,
                        &mut self.bytes,
                    )?;
                }
            }
        }
        if let Some(finish) = optional_text(choice, "finish_reason")? {
            self.finish = Some(finish.into());
            if !matches!(finish, "stop" | "tool_calls") {
                return Err(format!(
                    "llama.cpp stream did not complete normally (finish_reason={finish})"
                ));
            }
        }
        self.chunks += 1;
        Ok(())
    }
    pub fn has_visible_output(&self) -> bool {
        !self.thinking.is_empty() || !self.content.is_empty()
    }
    pub fn thinking(&self) -> &str {
        &self.thinking
    }
    pub fn content_chars(&self) -> usize {
        self.content.chars().count()
    }
    pub fn tool_fragment_count(&self) -> usize {
        self.tools.len()
    }
    pub fn ready_tool_call_count(&self) -> usize {
        self.tools
            .values()
            .filter(|parts| {
                !parts.name.trim().is_empty()
                    && serde_json::from_str::<Value>(&parts.arguments)
                        .is_ok_and(|arguments| arguments.is_object())
            })
            .count()
    }
    pub fn set_reasoning_diagnostics(&mut self, diagnostic: Diagnostic) {
        self.reasoning_diagnostics = Some(diagnostic);
    }
    pub fn progress(&self, round: usize) -> StreamProgress {
        let (thinking, thinking_truncated) = preview(&self.thinking);
        let (content, content_truncated) = preview(&self.content);
        StreamProgress {
            round,
            thinking,
            content,
            thinking_truncated,
            content_truncated,
            chunks: self.chunks,
            finish_reason: self.finish.clone(),
            tool_call_fragments: self.tools.len(),
            reasoning_diagnostics: self.reasoning_diagnostics.clone(),
            complete: false,
        }
    }
    pub fn response(&self) -> Result<Value, String> {
        if !self.done {
            return Err("llama.cpp stream did not complete: missing [DONE]".into());
        }
        let mut calls = Vec::new();
        for (expected, (&index, parts)) in self.tools.iter().enumerate() {
            if index != expected {
                return Err("llama.cpp tool call indices must be contiguous".into());
            }
            calls.push(json!({"type":"function","id":parts.id,"function":{"name":parts.name,"arguments":parts.arguments}}));
        }
        if self.finish.as_deref() == Some("tool_calls") && calls.is_empty() {
            return Err("llama.cpp tool_calls finish without tool calls".into());
        }
        Ok(json!({"choices":[{"finish_reason":self.finish,"message":{
            "role":"assistant","content":self.content,"tool_calls":calls
        }}]}))
    }
}
fn append(target: &mut String, part: Option<&str>, bytes: &mut usize) -> Result<(), String> {
    if let Some(part) = part {
        *bytes = bytes
            .checked_add(part.len())
            .ok_or("llama.cpp streaming size overflow")?;
        if *bytes > MAX_OUTPUT_BYTES {
            return Err("llama.cpp assembled output exceeds 4 MiB".into());
        }
        target.push_str(part);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn chunk(delta: Value, finish: Value) -> String {
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]}).to_string()
    }
    #[test]
    fn sse_handles_utf8_byte_splits_crlf_bom_comments_and_multiline_data() {
        let bytes = "\u{feff}: heartbeat\r\nevent: message\r\ndata: {\r\ndata: \"text\":\"한글\"}\r\n\r\ndata: [DONE]\r\n\r\n".as_bytes();
        let mut decoder = SseDecoder::default();
        let mut events = Vec::new();
        for byte in bytes {
            events.extend(decoder.push(&[*byte]).unwrap());
        }
        assert_eq!(events, vec!["{\n\"text\":\"한글\"}", "[DONE]"]);
    }
    #[test]
    fn sse_bounds_unterminated_lines_and_multiline_events() {
        let mut decoder = SseDecoder::default();
        assert!(decoder.push(&vec![b'x'; MAX_EVENT_BYTES + 1]).is_err());
        let mut decoder = SseDecoder::default();
        let data = format!("data: {}\n", "x".repeat(MAX_EVENT_BYTES / 2));
        decoder.push(data.as_bytes()).unwrap();
        assert!(decoder.push(data.as_bytes()).is_err());
    }
    #[test]
    fn assembles_parallel_tool_fragments_in_index_order_and_requires_done() {
        let mut partial = Completion::default();
        for data in [
            chunk(
                json!({"reasoning_content":"검토","tool_calls":[{"index":1,"id":"call-b","function":{"name":"second","arguments":"{\"n\":"}}]}),
                Value::Null,
            ),
            chunk(
                json!({"content":"candidate","tool_calls":[{"index":0,"id":"call-","function":{"name":"fi","arguments":"{}"}}]}),
                Value::Null,
            ),
            chunk(
                json!({"tool_calls":[{"index":0,"id":"a","function":{"name":"rst"}},{"index":1,"function":{"arguments":"2}"}}]}),
                json!("tool_calls"),
            ),
        ] {
            partial.consume(&data).unwrap();
        }
        assert!(partial.response().is_err());
        partial.consume("{\"choices\":[],\"usage\":{}}").unwrap();
        partial.consume("[DONE]").unwrap();
        let response = partial.response().unwrap();
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["id"],
            "call-a"
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            "first"
        );
        assert_eq!(
            response["choices"][0]["message"]["tool_calls"][1]["function"]["arguments"],
            "{\"n\":2}"
        );
        assert_eq!(partial.progress(1).thinking, "검토");
        assert!(!partial.progress(1).complete); // Adapter still must validate executable arguments.
        assert!(partial.consume("[DONE]").is_err());
    }
    #[test]
    fn malformed_or_nonfinal_streams_fail_the_contract() {
        for data in [
            "not json".into(),
            "[]".into(),
            "[DONE]".into(),
            chunk(json!({"role":"user"}), Value::Null),
            chunk(json!({"content":42}), Value::Null),
            chunk(json!({"tool_calls":null}), Value::Null),
            chunk(json!({"tool_calls":[{"index":true}]}), Value::Null),
            chunk(json!({"tool_calls":[{"index":128}]}), Value::Null),
            chunk(json!({"tool_calls":[{"index":0,"id":12}]}), Value::Null),
            chunk(
                json!({"tool_calls":[{"index":0,"function":[]}]}),
                Value::Null,
            ),
            chunk(json!({}), json!("length")),
            chunk(json!({}), json!("content_filter")),
            "{\"choices\":[{\"index\":1,\"delta\":{}}]}".into(),
            "{\"error\":{\"message\":\"model failed\"}}".into(),
        ] {
            assert!(Completion::default().consume(&data).is_err(), "{data}");
        }
        let mut partial = Completion::default();
        partial
            .consume(&chunk(json!({"content":"ok"}), json!("stop")))
            .unwrap();
        assert!(partial
            .consume(&chunk(json!({"content":"late"}), Value::Null))
            .is_err());
    }
    #[test]
    fn tool_call_finish_requires_calls_and_contiguous_indices() {
        for delta in [
            json!({}),
            json!({"tool_calls":[{"index":1,"function":{"name":"echo","arguments":"{}"}}]}),
        ] {
            let mut partial = Completion::default();
            partial.consume(&chunk(delta, json!("tool_calls"))).unwrap();
            partial.consume("[DONE]").unwrap();
            assert!(partial.response().is_err());
        }
    }
    #[test]
    fn bounded_previews_do_not_truncate_the_completed_answer() {
        let long = "한".repeat(10000);
        let mut partial = Completion::default();
        partial
            .consume(&chunk(
                json!({"reasoning_content":long,"content":long}),
                json!("stop"),
            ))
            .unwrap();
        partial.consume("[DONE]").unwrap();
        let progress = partial.progress(2);
        assert_eq!(progress.thinking.chars().count(), PREVIEW_CHARS);
        assert_eq!(progress.content.chars().count(), PREVIEW_CHARS);
        assert!(progress.thinking_truncated && progress.content_truncated);
        assert_eq!(
            partial.response().unwrap()["choices"][0]["message"]["content"],
            long
        );
    }
    #[test]
    fn assembled_output_has_a_total_memory_limit() {
        let mut partial = Completion::default();
        let data = chunk(json!({"content":"x".repeat(1024*1024)}), Value::Null);
        for _ in 0..4 {
            partial.consume(&data).unwrap();
        }
        assert!(partial.consume(&data).is_err());
    }
}
