//! Explicit native hosting selection. Funnel persists like the original launcher;
//! only the Cloudflare child created by this process is stopped on shutdown.
use serde_json::Value;
use std::{collections::BTreeMap, path::PathBuf, process::Stdio, time::Duration};
use tokio::process::{Child, Command};

pub struct Hosting {
    child: Option<Child>,
    pub description: String,
}
impl Hosting {
    pub async fn close(&mut self) -> Result<(), String> {
        if let Some(mut child) = self.child.take() {
            child
                .kill()
                .await
                .map_err(|_| "cannot stop owned cloudflared process")?;
        }
        Ok(())
    }
}
fn executable(values: &BTreeMap<String, String>, key: &str, default: &str) -> PathBuf {
    if let Some(path) = values.get(key) {
        return path.into();
    }
    #[cfg(windows)]
    if default == "tailscale" {
        for key in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(root) = values.get(key) {
                let path = PathBuf::from(root).join("Tailscale/tailscale.exe");
                if path.is_file() {
                    return path;
                }
            }
        }
    }
    default.into()
}
async fn cli(path: &std::path::Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut command = Command::new(path);
    command.args(args).stdin(Stdio::null()).kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| "hosting CLI timed out")?
        .map_err(|_| {
            "hosting CLI unavailable; install it or select REMOTE_HOSTING_PROVIDER=none"
        })?;
    if !output.status.success() {
        // Do not echo process output: providers may include credentials in errors.
        return Err(format!("hosting CLI failed ({})", output.status));
    }
    if output.stdout.len() > 1024 * 1024 {
        return Err("hosting status exceeds limit".into());
    }
    Ok(output.stdout)
}
/// Return a matching public root route, or reject an occupied root route. Never
/// reset or overwrite a route belonging to another service.
fn funnel_route(status: &Value, port: u16) -> Result<Option<String>, String> {
    if status.is_null() {
        return Ok(None);
    }
    if !status.is_object() {
        return Err("invalid Tailscale status schema".into());
    }
    if status
        .pointer("/TCP/443")
        .is_some_and(|v| v.get("HTTPS") != Some(&Value::Bool(true)))
    {
        return Err("Tailscale TCP 443 is used by another service".into());
    }
    let Some(web) = status.get("Web") else {
        return Ok(None);
    };
    if web.is_null() {
        return Ok(None);
    }
    let web = web.as_object().ok_or("invalid Tailscale Web status")?;
    for (host, route) in web {
        if !host.ends_with(":443") {
            continue;
        }
        let Some(root) = route.get("Handlers").and_then(|h| h.get("/")) else {
            continue;
        };
        let matches = root
            .get("Proxy")
            .and_then(Value::as_str)
            .is_some_and(|proxy| {
                reqwest::Url::parse(proxy).ok().is_some_and(|u| {
                    u.scheme() == "http"
                        && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                        && u.port_or_known_default() == Some(port)
                        && matches!(u.path(), "" | "/")
                        && u.query().is_none()
                        && u.fragment().is_none()
                        && u.username().is_empty()
                        && u.password().is_none()
                })
            });
        if !matches {
            return Err("Tailscale HTTPS root is used by another service; configure the MAI route explicitly".into());
        }
        if status
            .get("AllowFunnel")
            .and_then(|v| v.get(host))
            .and_then(Value::as_bool)
            == Some(true)
        {
            return Ok(Some(format!("https://{}", host.trim_end_matches(":443"))));
        }
    }
    // A non-HTTPS TCP listener also owns this port.
    if status
        .pointer("/TCP/443")
        .is_some_and(|v| v.get("HTTPS") != Some(&Value::Bool(true)))
    {
        return Err("Tailscale TCP 443 is used by another service".into());
    }
    Ok(None)
}
pub async fn start(values: &BTreeMap<String, String>, port: u16) -> Result<Hosting, String> {
    let provider = values
        .get("REMOTE_HOSTING_PROVIDER")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "none".into());
    match provider.as_str() {
        "none" => Ok(Hosting {
            child: None,
            description: "local HTTP only".into(),
        }),
        "tailscale" => {
            let path = executable(values, "MAI_RUST_TAILSCALE_COMMAND", "tailscale");
            let read = || async {
                serde_json::from_slice::<Value>(&cli(&path, &["funnel", "status", "--json"]).await?)
                    .map_err(|_| "invalid Tailscale JSON status".to_string())
            };
            let before = read().await?;
            let url = if let Some(url) = funnel_route(&before, port)? {
                url
            } else {
                cli(
                    &path,
                    &[
                        "funnel",
                        "--bg",
                        "--yes",
                        "--https=443",
                        &format!("http://127.0.0.1:{port}"),
                    ],
                )
                .await?;
                funnel_route(&read().await?, port)?
                    .ok_or("Tailscale did not report the requested public route")?
            };
            Ok(Hosting {
                child: None,
                description: format!(
                    "Funnel route configured: {url}; external reachability has not been probed"
                ),
            })
        }
        "cloudflare" => {
            let token = values
                .get("CLOUDFLARE_TUNNEL_TOKEN")
                .filter(|s| !s.trim().is_empty())
                .ok_or("cloudflare requires CLOUDFLARE_TUNNEL_TOKEN")?;
            let path = executable(values, "MAI_RUST_CLOUDFLARED_COMMAND", "cloudflared");
            let mut child = Command::new(path)
                .args(["tunnel", "--no-autoupdate", "run"])
                .env("TUNNEL_TOKEN", token)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| "cannot start cloudflared; install the official connector")?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            if let Some(status) = child.try_wait().map_err(|_| "cannot inspect cloudflared")? {
                return Err(format!("cloudflared exited during startup ({status})"));
            }
            Ok(Hosting{child:Some(child),description:"Cloudflare connector started; confirm the public-hostname route and Healthy state in the dashboard".into()})
        }
        _ => Err("REMOTE_HOSTING_PROVIDER must be none/tailscale/cloudflare".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn funnel_requires_correct_public_route_and_never_overwrites_other_services() {
        let mut value = json!({"TCP":{"443":{"HTTPS":true}},"Web":{"mai.example.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8000"}}}},"AllowFunnel":{"mai.example.ts.net:443":true}});
        assert_eq!(
            funnel_route(&value, 8000).unwrap().as_deref(),
            Some("https://mai.example.ts.net")
        );
        assert!(funnel_route(&value, 8001).is_err());
        value["AllowFunnel"]["mai.example.ts.net:443"] = json!(false);
        assert!(funnel_route(&value, 8000).unwrap().is_none());
        assert!(funnel_route(&json!({"TCP":{"443":{"TCPForward":"127.0.0.1:22"}}}), 8000).is_err());
        assert!(funnel_route(&Value::Null, 8000).unwrap().is_none());
    }
    #[tokio::test]
    async fn selection_and_errors_never_echo_tunnel_token() {
        let mut values = BTreeMap::from([("REMOTE_HOSTING_PROVIDER".into(), "none".into())]);
        assert!(start(&values, 8000)
            .await
            .unwrap()
            .description
            .contains("local"));
        values.insert("REMOTE_HOSTING_PROVIDER".into(), "cloudflare".into());
        assert!(start(&values, 8000).await.is_err());
        values.insert("CLOUDFLARE_TUNNEL_TOKEN".into(), "secret-fixture".into());
        values.insert(
            "MAI_RUST_CLOUDFLARED_COMMAND".into(),
            "/nonexistent/mai-cloudflared".into(),
        );
        assert!(!start(&values, 8000)
            .await
            .err()
            .unwrap()
            .contains("secret-fixture"));
    }
}
