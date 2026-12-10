//! Owner-only, isolated Chromium search. Native HTTP remains independent.
use crate::Registry;
use chromiumoxide::{Browser, BrowserConfig};
use futures::StreamExt;
use serde_json::{json, Value};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

async fn search_provider(query: &str, max: usize, provider: &str) -> Result<Value, String> {
    let endpoint = if provider == "bing" { "https://www.bing.com/search" } else { "https://www.google.com/search" };
    let mut url = reqwest::Url::parse(endpoint).map_err(|e| e.to_string())?;
    url.query_pairs_mut().append_pair("q", query).append_pair("hl", "ko");
    let profile = tempfile::tempdir().map_err(|e| e.to_string())?;
    let mut config = BrowserConfig::builder().user_data_dir(profile.path());
    if let Some(path) = std::env::var_os("MAI_RUST_CHROME_PATH") {
        config = config.chrome_executable(std::path::PathBuf::from(path));
    }
    let (mut browser, mut handler) = Browser::launch(config.build().map_err(|e| e.to_string())?)
        .await.map_err(|e| e.to_string())?;
    let diagnostics = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let handler_diagnostics = diagnostics.clone();
    let pump = tokio::spawn(async move {
        while let Some(event) = handler.next().await {
            if let Err(error) = event {
                eprintln!("Chromium CDP event error: {error}");
                if let Ok(mut errors) = handler_diagnostics.lock() {
                    if errors.len() == 8 { errors.remove(0); }
                    errors.push(error.to_string());
                }
            }
        }
        eprintln!("Chromium CDP event stream ended");
    });
    let result = async {
        let page = browser.new_page(url.as_str()).await.map_err(|e| format!("CDP new_page: {e}"))?;
        let script = format!(r#"JSON.stringify(Array.from(document.querySelectorAll('a:has(h3),li.b_algo h2 a')).slice(0, {}).map(a=>({{title:(a.querySelector('h3')||a).innerText,url:a.href}})))"#, max);
        for _ in 0..12 {
            let raw: String = page.evaluate(script.as_str()).await.map_err(|e| format!("CDP evaluate: {e}"))?
                .into_value().map_err(|e| e.to_string())?;
            let rows: Vec<Value> = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            let mut seen = HashSet::new();
            let mut results = Vec::new();
            for row in rows {
                let (Some(title), Some(raw)) = (row["title"].as_str(), row["url"].as_str()) else { continue; };
                let Ok(target) = reqwest::Url::parse(raw) else { continue; };
                if !matches!(target.scheme(), "https" | "http") || target.host_str().is_none() || !target.username().is_empty() || target.password().is_some() || !seen.insert(target.to_string()) { continue; }
                results.push(json!({"rank":results.len()+1,"title":title,"url":target.as_str(),"snippet":""}));
            }
            if !results.is_empty() {
                return Ok(json!({"query":query,"provider":format!("chromiumoxide_{provider}"),"results":results,"max_results":max,"complete":false}));
            }
            let blocked = page.evaluate("location.pathname.startsWith('/sorry/') || !!document.querySelector('form[action*=sorry],iframe[src*=recaptcha]')").await.ok().and_then(|v| v.into_value::<bool>().ok()).unwrap_or(false);
            if blocked { break; }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let diagnostic = page.evaluate("JSON.stringify({title:document.title,url:location.origin+location.pathname,challenge:!!document.querySelector('form[action*=sorry],iframe[src*=recaptcha]'),headings:document.querySelectorAll('h3').length})").await.ok().and_then(|v| v.into_value::<String>().ok()).unwrap_or_default();
        Err(format!("Chromium returned no recognizable search results; page: {diagnostic}"))
    }.await;
    let _ = tokio::time::timeout(Duration::from_secs(5), browser.close()).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), browser.wait()).await;
    pump.abort();
    result.map_err(|error: String| {
        let details = diagnostics.lock().map(|errors| errors.join("; ")).unwrap_or_default();
        if details.is_empty() { error } else { format!("{error}; CDP events: {details}") }
    })
}

async fn search(query: &str, max: usize) -> Result<Value, String> {
    match search_provider(query, max, "google").await {
        Ok(value) => Ok(value),
        Err(google) => search_provider(query, max, "bing").await.map_err(|bing| format!("Google: {google}; Bing: {bing}")),
    }
}

pub fn register_search(registry: &mut Registry, cancel: CancellationToken) -> Result<(), String> {
    if std::env::var("MAI_RUST_ENABLE_NATIVE_BROWSER").ok().as_deref() == Some("0") { return Ok(()); }
    let Some(mut tool) = registry.take("web_search") else { return Ok(()); };
    let fallback = tool.invoke.clone();
    tool.timeout = Duration::from_secs(300);
    tool.schema.description = "Search public web using isolated native Chromium, with independent DuckDuckGo fallback.".into();
    tool.invoke = Arc::new(move |args| {
        let cancel = cancel.clone();
        let fallback = fallback.clone();
        Box::pin(async move {
            let query = args["query"].as_str().ok_or("query required")?;
            let max = args["max_results"].as_u64().unwrap_or(10) as usize;
            if query.trim().is_empty() || query.chars().count() > 4096 || !(1..=50).contains(&max) { return Err("invalid search query/result limit".into()); }
            let error = tokio::select! {
                _ = cancel.cancelled() => return Err("web search cancelled".into()),
                result = tokio::time::timeout(Duration::from_secs(110), search(query,max)) => match result {
                    Ok(Ok(value)) => return Ok(value),
                    Ok(Err(error)) => error,
                    Err(_) => "Chromium search timed out".into(),
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => Err("web search cancelled".into()),
                result = fallback(args) => result.map_err(|e| format!("Chromium: {error}; native search: {e}")),
            }
        })
    });
    registry.register(tool)
}
