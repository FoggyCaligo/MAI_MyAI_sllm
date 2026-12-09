use super::protocol::{Connection, Handoff, Prepare, Ready, Receipt};
use mai_runtime::{Registry, Tool, ToolSchema};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::Mutex;
#[derive(Clone)]
pub struct Client {
    connection: Connection,
    http: reqwest::Client,
}
impl Client {
    pub fn new(connection: Connection) -> Result<Self, String> {
        connection.validate()?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| "cannot initialize manager client")?;
        Ok(Self { connection, http })
    }
    pub fn from_settings(values: &BTreeMap<String, String>) -> Result<Option<Self>, String> {
        let Some(value) = values.get("MAI_NATIVE_MANAGER_CONNECTION") else {
            return Ok(None);
        };
        let connection = serde_json::from_str(value)
            .map_err(|_| "invalid native manager connection (credentials omitted)")?;
        Self::new(connection).map(Some)
    }
    pub fn instance(&self) -> &str {
        &self.connection.instance
    }
    pub fn authorized(&self, header: Option<&str>) -> bool {
        self.connection.authorized(header)
    }
    async fn post(&self, path: &str, body: &impl serde::Serialize) -> Result<Value, String> {
        let mut response = tokio::time::timeout(
            Duration::from_secs(50),
            self.http
                .post(format!(
                    "{}{}",
                    self.connection.url.trim_end_matches('/'),
                    path
                ))
                .bearer_auth(&self.connection.secret)
                .json(body)
                .send(),
        )
        .await
        .map_err(|_| "manager response timed out")?
        .map_err(|_| "native manager unavailable")?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(b) = response
            .chunk()
            .await
            .map_err(|_| "manager response interrupted")?
        {
            if bytes.len() + b.len() > 64 * 1024 {
                return Err("manager response exceeds limit".into());
            }
            bytes.extend_from_slice(&b);
        }
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| "invalid manager response")?;
        if !status.is_success() {
            return Err(value["detail"]
                .as_str()
                .unwrap_or("manager rejected lifecycle request")
                .to_string());
        }
        Ok(value)
    }
    pub async fn ready(&self, port: u16) -> Result<(), String> {
        self.post(
            "/ready",
            &Ready {
                instance: self.instance().into(),
                pid: std::process::id(),
                port,
            },
        )
        .await
        .map(|_| ())
    }
    pub async fn prepare(&self, run: &str, update: bool) -> Result<Receipt, String> {
        self.status().await?;
        let value = self
            .post(
                "/restart",
                &Prepare {
                    run_id: run.into(),
                    update,
                },
            )
            .await?;
        let ticket: Receipt =
            serde_json::from_value(value).map_err(|_| "invalid restart receipt")?;
        if ticket.status != "accepted"
            || ticket.result_confirmed
            || uuid::Uuid::parse_str(&ticket.request_id).is_err()
            || ticket.update != update
        {
            return Err("incompatible restart receipt".into());
        }
        Ok(ticket)
    }
    pub async fn handoff(
        &self,
        run: &str,
        receipt: &Receipt,
        completed: bool,
    ) -> Result<(), String> {
        self.post(
            "/handoff",
            &Handoff {
                run_id: run.into(),
                request_id: receipt.request_id.clone(),
                completed,
            },
        )
        .await
        .map(|_| ())
    }
    pub async fn cancel_run(&self, run: &str) -> Result<(), String> {
        self.post("/cancel-run", &json!({"run_id":run}))
            .await
            .map(|_| ())
    }
    pub async fn stop(&self) -> Result<(), String> {
        self.status().await?;
        self.post("/stop", &json!({})).await.map(|_| ())
    }
    pub async fn status(&self) -> Result<Value, String> {
        let value = self.post("/status", &json!({})).await?;
        if value["manager_id"] != self.connection.manager_id {
            return Err("native manager identity mismatch".into());
        }
        Ok(value)
    }
}
#[derive(Default)]
pub struct RunRestart {
    pub attempted: bool,
    pub receipt: Option<Receipt>,
}
pub type Ticket = Arc<Mutex<RunRestart>>;
pub struct RunGuard {
    client: Client,
    run: String,
    ticket: Ticket,
    finished: bool,
}
impl RunGuard {
    pub fn new(client: Client, run: String, ticket: Ticket) -> Self {
        Self {
            client,
            run,
            ticket,
            finished: false,
        }
    }
    pub async fn finish(&mut self, completed: bool) -> Result<Option<Value>, String> {
        let ticket = self.ticket.lock().await;
        if !ticket.attempted {
            self.finished = true;
            return Ok(None);
        }
        let receipt = ticket.receipt.clone();
        drop(ticket);
        if let Some(receipt) = receipt {
            self.client.handoff(&self.run, &receipt, completed).await?;
            self.finished = true;
            Ok(Some(
                json!({"status":if completed{"handed_off"}else{"cancelled"},"request_id":receipt.request_id,"result_confirmed":false}),
            ))
        } else {
            self.client.cancel_run(&self.run).await?;
            self.finished = true;
            Ok(Some(json!({"status":"cancelled","result_confirmed":false})))
        }
    }
}
impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let client = self.client.clone();
        let run = self.run.clone();
        let ticket = self.ticket.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if ticket.lock().await.attempted {
                    if let Err(e) = client.cancel_run(&run).await {
                        eprintln!("restart cancellation was not acknowledged: {e}");
                    }
                }
            });
        }
    }
}
const RESTART_TOOL_DESCRIPTION: &str = "Restart the currently running MAI host service so deployed code changes take effect. This is a controlled stop-and-start, NOT a permanent shutdown of MAI or its LLM. An independent native manager survives the old MAI process, stops MAI and its managed model runtime, then launches both again. With update=true, the manager fetches and fast-forwards only origin/dev after checking local changes; with update=false, it restarts the current checkout without fetching code. Current in-flight chat, model and tool operations end and do not automatically resume. Invoke ONLY when the owner's current request explicitly authorizes restart or its established task scope explicitly includes applying completed changes to the running MAI. Do not infer consent from substring matching and do not request a second UI confirmation for an authorized request. Finish file writes and tests first, then call restart as the final tool operation. The result reports only that the independent manager accepted the handoff, NOT that restart completed.";

pub fn register_restart_tool(
    registry: &mut Registry,
    client: Client,
    run_id: String,
    ticket: Ticket,
) -> Result<(), String> {
    registry.register(Tool {
        schema: ToolSchema {
            name: "restart".into(),
            description: RESTART_TOOL_DESCRIPTION.into(),
            parameters: json!({
                "type":"object",
                "properties":{"update":{"type":"boolean"}},
                "required":["update"],
                "additionalProperties":false
            }),
        },
        timeout: Duration::from_secs(60),
        invoke: Arc::new(move |args| {
            let client = client.clone();
            let run = run_id.clone();
            let ticket = ticket.clone();
            Box::pin(async move {
                ticket.lock().await.attempted = true;
                let receipt = client
                    .prepare(
                        &run,
                        args["update"].as_bool().ok_or("update boolean required")?,
                    )
                    .await?;
                ticket.lock().await.receipt = Some(receipt.clone());
                serde_json::to_value(receipt).map_err(|e| e.to_string())
            })
        }),
    })?;
    registry.mark_terminal("restart")
}
