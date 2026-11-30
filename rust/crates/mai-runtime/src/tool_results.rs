//! Run-local exact tool evidence with bounded Unicode character pages.
use crate::{Registry, Tool, ToolSchema};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;
const MAX_STORED_BYTES: usize = 64 * 1024 * 1024;
pub struct Results {
    inline: usize,
    bytes: usize,
    originals: HashMap<String, String>,
}
impl Results {
    pub fn new(inline: usize) -> Result<Self, String> {
        if !(1024..=1_000_000).contains(&inline) {
            return Err("inline tool limit must be 1024..=1000000".into());
        }
        Ok(Self {
            inline,
            bytes: 0,
            originals: HashMap::new(),
        })
    }
    pub fn view(&mut self, value: &Value) -> Result<Value, String> {
        let text = value.to_string();
        if text.chars().count() <= self.inline {
            return Ok(value.clone());
        }
        if self
            .bytes
            .checked_add(text.len())
            .is_none_or(|n| n > MAX_STORED_BYTES)
        {
            return Err(
                "run tool evidence exceeds 64 MiB; results were not silently discarded".into(),
            );
        }
        let id = Uuid::new_v4().to_string();
        self.bytes += text.len();
        self.originals.insert(id.clone(), text);
        self.read(&id, 0, self.inline - 512)
    }
    pub fn read(&self, id: &str, offset: usize, limit: usize) -> Result<Value, String> {
        if limit == 0 || limit > self.inline - 512 {
            return Err(format!("limit must be 1..={}", self.inline - 512));
        }
        let text = self
            .originals
            .get(id)
            .ok_or("unknown result_id in this run")?;
        let total = text.chars().count();
        if offset > total {
            return Err("offset exceeds original result length".into());
        }
        let mut page: String = text.chars().skip(offset).take(limit).collect();
        loop {
            let returned = page.chars().count();
            let next = offset + returned;
            let result = json!({"result_id":id,"total_chars":total,"offset":offset,"returned_chars":returned,"next_offset":next,"complete":next==total,"max_read_chars":self.inline-512,"read_with":"tool_result_read","content":page});
            let size = result.to_string().chars().count();
            if size <= self.inline {
                return Ok(result);
            }
            if returned == 0 {
                return Err("tool result metadata exceeds inline budget".into());
            }
            page = page
                .chars()
                .take(returned.saturating_sub((size - self.inline).min(returned)))
                .collect();
        }
    }
}
pub fn register(registry: &mut Registry, store: &Arc<Mutex<Results>>) -> Result<(), String> {
    let store = store.clone();
    registry.register(Tool{
        schema:ToolSchema{name:"tool_result_read".into(),description:"Read exact original tool output from this run by result_id, Unicode character offset and limit. complete=false is a partial result. Continue from next_offset; respect max_read_chars. Identifiers never grant access to other runs.".into(),parameters:json!({"type":"object","properties":{"result_id":{"type":"string","minLength":1},"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1}},"required":["result_id","offset","limit"],"additionalProperties":false})},
        timeout:Duration::from_secs(5),invoke:Arc::new(move|a|{let store=store.clone();Box::pin(async move{
            store.lock().map_err(|_|"tool evidence lock poisoned")?.read(a["result_id"].as_str().ok_or("result_id required")?,a["offset"].as_u64().ok_or("offset required")? as usize,a["limit"].as_u64().ok_or("limit required")? as usize)
        })})
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_pages_reconstruct_exact_original_and_are_run_private() {
        let value = json!({"원문":"한글🙂\"\\\n".repeat(1000),"unit":"억원"});
        let mut store = Results::new(1024).unwrap();
        let first = store.view(&value).unwrap();
        let id = first["result_id"].as_str().unwrap();
        assert!(!first["complete"].as_bool().unwrap());
        let mut offset = 0;
        let mut recovered = String::new();
        loop {
            let p = store.read(id, offset, 512).unwrap();
            recovered.push_str(p["content"].as_str().unwrap());
            offset = p["next_offset"].as_u64().unwrap() as usize;
            if p["complete"] == true {
                break;
            }
        }
        assert_eq!(recovered, value.to_string());
        assert_eq!(serde_json::from_str::<Value>(&recovered).unwrap(), value);
        assert!(store.read(id, 0, 513).is_err());
        assert!(store.read(id, offset + 1, 1).is_err());
        assert!(Results::new(1024).unwrap().read(id, 0, 1).is_err());
        assert_eq!(store.view(&json!({"ok":true})).unwrap(), json!({"ok":true}));
    }
}
