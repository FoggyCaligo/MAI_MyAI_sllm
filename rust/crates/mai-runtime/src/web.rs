//! Public HTTP retrieval with per-hop DNS/IP validation and pinned resolution.
//! Redirects are followed explicitly; there is no browser/provider fallback.
use crate::{Registry, Tool, ToolSchema};
use reqwest::{Client, Url};
use scraper::{Html, Selector};
use serde_json::{json, Value};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
const MAX_BYTES: usize = 2 * 1024 * 1024;
pub fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let denied = [
                "0.0.0.0/8",
                "10.0.0.0/8",
                "100.64.0.0/10",
                "127.0.0.0/8",
                "169.254.0.0/16",
                "172.16.0.0/12",
                "192.0.0.0/24",
                "192.0.2.0/24",
                "192.88.99.0/24",
                "192.168.0.0/16",
                "198.18.0.0/15",
                "198.51.100.0/24",
                "203.0.113.0/24",
                "224.0.0.0/4",
                "240.0.0.0/4",
            ];
            !denied.iter().any(|n| {
                n.parse::<ipnet::Ipv4Net>()
                    .expect("constant CIDR")
                    .contains(&v)
            })
        }
        IpAddr::V6(v) => {
            if let Some(v4) = v.to_ipv4_mapped() {
                return public_ip(IpAddr::V4(v4));
            }
            let allowed = "2000::/3".parse::<ipnet::Ipv6Net>().unwrap();
            let denied = ["2001::/32", "2001:db8::/32", "2002::/16"];
            allowed.contains(&v)
                && !denied
                    .iter()
                    .any(|n| n.parse::<ipnet::Ipv6Net>().unwrap().contains(&v))
        }
    }
}
fn url(raw: &str) -> Result<Url, String> {
    let u = Url::parse(raw).map_err(|e| e.to_string())?;
    if !matches!(u.scheme(), "http" | "https")
        || !u.username().is_empty()
        || u.password().is_some()
        || u.host_str().is_none()
        || u.port_or_known_default() == Some(0)
    {
        return Err("public HTTP(S) URL without credentials required".into());
    }
    Ok(u)
}
async fn client(u: &Url) -> Result<Client, String> {
    let host = u.host_str().ok_or("host missing")?;
    let host = host.trim_matches(['[', ']']);
    let port = u.port_or_known_default().ok_or("port missing")?;
    let addresses = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        tokio::net::lookup_host((host, port))
            .await
            .map_err(|e| format!("DNS resolution: {e}"))?
            .collect::<Vec<_>>()
    };
    if addresses.is_empty() || addresses.iter().any(|a| !public_ip(a.ip())) {
        return Err("private, local or reserved network destination is forbidden".into());
    }
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(host, &addresses)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .user_agent("MAI-native-web/0.1")
        .build()
        .map_err(|e| e.to_string())
}
struct Page {
    url: String,
    kind: String,
    bytes: Vec<u8>,
}
async fn get(raw: &str) -> Result<Page, String> {
    let mut current = url(raw)?;
    for hop in 0..=5 {
        let mut response = client(&current)
            .await?
            .get(current.clone())
            .header(
                "accept",
                "text/html, text/plain, application/json, application/xhtml+xml",
            )
            .send()
            .await
            .map_err(|e| format!("web HTTP request: {e}"))?;
        if response.status().is_redirection() {
            if hop == 5 {
                return Err("web redirect limit exceeded".into());
            }
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("redirect location missing")?;
            current = url(current.join(location).map_err(|e| e.to_string())?.as_str())?;
            continue;
        }
        if !response.status().is_success() {
            return Err(format!("web HTTP {} at {}", response.status(), current));
        }
        let kind = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        if !(kind.starts_with("text/")
            || kind.starts_with("application/json")
            || kind.starts_with("application/xhtml+xml"))
        {
            return Err(format!("unsupported web content type: {kind}"));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
            if bytes.len() + chunk.len() > MAX_BYTES {
                return Err("web response exceeds 2 MiB".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(Page {
            url: current.to_string(),
            kind,
            bytes,
        });
    }
    Err("redirect did not terminate".into())
}
fn page_text(page: &Page) -> Result<String, String> {
    let charset = page
        .kind
        .split(';')
        .skip(1)
        .find_map(|s| s.trim().strip_prefix("charset="))
        .unwrap_or("utf-8")
        .trim_matches(['\"', '\'']);
    crate::documents::decode(&page.bytes, charset)
}
fn selector(css: &str) -> Result<Selector, String> {
    Selector::parse(css).map_err(|e| e.to_string())
}
pub(crate) async fn json(raw: &str) -> Result<Value, String> {
    let page = get(raw).await?;
    let value: Value =
        serde_json::from_slice(&page.bytes).map_err(|e| format!("invalid provider JSON: {e}"))?;
    if !value.is_object() {
        return Err("provider JSON must be an object".into());
    }
    Ok(value)
}
pub async fn fetch(raw: &str, max_chars: usize) -> Result<Value, String> {
    if max_chars == 0 || max_chars > 1_000_000 {
        return Err("max_chars outside 1..=1000000".into());
    }
    let page = get(raw).await?;
    let raw_text = page_text(&page)?;
    let (title, text) =
        if page.kind.starts_with("text/html") || page.kind.starts_with("application/xhtml+xml") {
            let doc = Html::parse_document(&raw_text);
            let title = doc
                .select(&selector("title")?)
                .next()
                .map(|n| n.text().collect::<String>())
                .unwrap_or_default();
            let text = doc
                .root_element()
                .descendants()
                .filter_map(|n| {
                    n.value().as_text().filter(|_| {
                        !n.ancestors().any(|a| {
                            a.value().as_element().is_some_and(|e| {
                                matches!(e.name(), "script" | "style" | "noscript" | "template")
                            })
                        })
                    })
                })
                .map(|t| t.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (title, text)
        } else {
            (String::new(), raw_text)
        };
    let truncated = text.chars().count() > max_chars;
    let content: String = text.chars().take(max_chars).collect();
    Ok(
        json!({"url":raw,"final_url":page.url,"title":title,"content":content,"content_type":page.kind,"truncated":truncated}),
    )
}
pub async fn search(query: &str, max: usize) -> Result<Value, String> {
    if query.trim().is_empty() || query.chars().count() > 4096 || !(1..=50).contains(&max) {
        return Err("invalid search query/result limit".into());
    }
    match search_html(query, max).await {
        Ok(result) => Ok(result),
        Err(html_error) => match search_lite(query, max).await {
            Ok(result) => Ok(result),
            Err(lite_error) => Err(format!("DuckDuckGo HTML: {html_error}; Lite: {lite_error}")),
        },
    }
}

async fn search_lite(query: &str, max: usize) -> Result<Value, String> {
    let mut endpoint = Url::parse("https://lite.duckduckgo.com/lite/").unwrap();
    endpoint.query_pairs_mut().append_pair("q", query).append_pair("kl", "kr-kr");
    let page = get(endpoint.as_str()).await?;
    let source = page_text(&page)?;
    let doc = Html::parse_document(&source);
    if doc.select(&selector("form#challenge-form")?).next().is_some() {
        return Err("DuckDuckGo Lite requires a browser challenge".into());
    }
    let mut results = Vec::new();
    for link in doc.select(&selector("a.result-link")?) {
        let Some(href) = link.value().attr("href") else { continue; };
        let Ok(target) = endpoint.join(href) else { continue; };
        let resolved = target.query_pairs().find(|(k, _)| k == "uddg")
            .map(|(_, v)| v.into_owned()).unwrap_or_else(|| target.to_string());
        let Ok(resolved) = url(&resolved) else { continue; };
        results.push(json!({"rank":results.len()+1,"title":link.text().collect::<String>(),"url":resolved.to_string(),"snippet":""}));
        if results.len() >= max { break; }
    }
    if results.is_empty() {
        return Err("DuckDuckGo Lite returned no recognizable results".into());
    }
    Ok(json!({"query":query,"provider":"duckduckgo_lite","results":results,"max_results":max,"complete":false}))
}

async fn search_html(query: &str, max: usize) -> Result<Value, String> {
    if query.trim().is_empty() || query.chars().count() > 4096 || max == 0 || max > 50 {
        return Err("invalid search query/result limit".into());
    }
    let mut endpoint = Url::parse("https://html.duckduckgo.com/html/").unwrap();
    endpoint
        .query_pairs_mut()
        .append_pair("q", query)
        .append_pair("kl", "kr-kr");
    let page = get(endpoint.as_str()).await?;
    let source = page_text(&page)?;
    let doc = Html::parse_document(&source);
    if doc
        .select(&selector("form#challenge-form")?)
        .next()
        .is_some()
    {
        return Err(
            "DuckDuckGo requires a browser challenge; no search results were returned".into(),
        );
    }
    let rows = selector(".result")?;
    let links = selector("a.result__a")?;
    let snippets = selector(".result__snippet")?;
    let mut results = Vec::new();
    for row in doc.select(&rows) {
        let Some(link) = row.select(&links).next() else {
            continue;
        };
        let Some(href) = link.value().attr("href") else {
            continue;
        };
        let target = Url::parse(&page.url)
            .unwrap()
            .join(href)
            .map_err(|e| e.to_string())?;
        let resolved = target
            .query_pairs()
            .find(|(k, _)| k == "uddg")
            .map(|(_, v)| v.into_owned())
            .unwrap_or_else(|| target.to_string());
        let resolved = url(&resolved)?;
        let snippet = row
            .select(&snippets)
            .next()
            .map(|n| n.text().collect::<String>())
            .unwrap_or_default();
        results.push(json!({"rank":results.len()+1,"title":link.text().collect::<String>(),"url":resolved.to_string(),"snippet":snippet.chars().take(160).collect::<String>()}));
        if results.len() >= max {
            break;
        }
    }
    if results.is_empty() && doc.select(&selector(".no-results")?).next().is_none() {
        return Err("DuckDuckGo response did not match the search result contract".into());
    }
    Ok(
        json!({"query":query,"provider":"duckduckgo_html","results":results,"max_results":max,"complete":false}),
    )
}
pub fn register_web(registry: &mut Registry) -> Result<(), String> {
    registry.register(Tool{schema:ToolSchema{name:"web_fetch".into(),description:"Fetch a public HTTP(S) text/HTML/JSON page. Each redirect is validated. Private networks and browser login sessions are unsupported; use the explicit browser tool when needed.".into(),parameters:json!({"type":"object","properties":{"url":{"type":"string"},"max_chars":{"type":"integer","minimum":1,"maximum":1000000}},"required":["url"],"additionalProperties":false})},timeout:Duration::from_secs(90),invoke:Arc::new(|args|Box::pin(async move{fetch(args["url"].as_str().ok_or("URL required")?,args["max_chars"].as_u64().unwrap_or(33333)as usize).await}))})?;
    registry.register(Tool{schema:ToolSchema{name:"web_search".into(),description:"Search public web results using DuckDuckGo HTML with Lite fallback. Returns observed titles and URLs; challenges are reported explicitly.".into(),parameters:json!({"type":"object","properties":{"query":{"type":"string","minLength":1},"max_results":{"type":"integer","minimum":1,"maximum":50}},"required":["query"],"additionalProperties":false})},timeout:Duration::from_secs(140),invoke:Arc::new(|args|Box::pin(async move{search(args["query"].as_str().ok_or("query required")?,args["max_results"].as_u64().unwrap_or(10)as usize).await}))})
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_network_boundary_includes_mapped_ipv6_and_reserved_ranges() {
        for ip in [
            "127.0.0.1",
            "10.2.3.4",
            "100.64.0.1",
            "169.254.169.254",
            "192.168.0.1",
            "198.18.0.1",
            "203.0.113.1",
            "224.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "fe80::1",
            "fd00::1",
            "2001:db8::1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(public_ip(ip.parse().unwrap()));
        }
    }
    #[tokio::test]
    async fn forbidden_urls_fail_without_any_http_request() {
        for target in [
            "http://127.0.0.1:9/",
            "http://2130706433/",
            "http://[::ffff:127.0.0.1]/",
            "file:///etc/passwd",
            "https://user:secret@example.com/",
        ] {
            assert!(fetch(target, 500).await.is_err(), "{target}");
        }
    }
}
