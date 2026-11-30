use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Connection {
    pub version: u32,
    pub url: String,
    pub secret: String,
    pub instance: String,
    pub manager_id: String,
}
impl Connection {
    pub fn validate(&self) -> Result<(), String> {
        let url = reqwest::Url::parse(&self.url).map_err(|_| "invalid manager URL")?;
        if self.version != 1
            || url.scheme() != "http"
            || url.host_str() != Some("127.0.0.1")
            || url.port().is_none()
            || url.path() != format!("/native/{}/", self.manager_id)
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || self.secret.len() != 64
            || !self.secret.bytes().all(|b| b.is_ascii_hexdigit())
            || uuid::Uuid::parse_str(&self.instance).is_err()
            || uuid::Uuid::parse_str(&self.manager_id).is_err()
        {
            return Err("invalid native manager connection".into());
        }
        Ok(())
    }
    pub fn authorized(&self, header: Option<&str>) -> bool {
        use subtle::ConstantTimeEq;
        header
            .and_then(|s| s.strip_prefix("Bearer "))
            .is_some_and(|s| bool::from(s.as_bytes().ct_eq(self.secret.as_bytes())))
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prepare {
    pub run_id: String,
    pub update: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    pub run_id: String,
    pub request_id: String,
    pub completed: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ready {
    pub instance: String,
    pub pid: u32,
    pub port: u16,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub status: String,
    pub request_id: String,
    pub update: bool,
    pub result_confirmed: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub version: u32,
    pub source_bin: PathBuf,
    pub target_dir: PathBuf,
    pub target: Option<String>,
    pub release: bool,
}
