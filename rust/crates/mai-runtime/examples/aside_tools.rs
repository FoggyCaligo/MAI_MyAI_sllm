//! 도구 목록만 조회하는 연결 진단. 페이지와 계정은 조작하지 않는다.
use mai_runtime::aside_browser::{AsideBrowser, AsideConfig};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = AsideConfig::from_settings(
        Some("1"),
        std::env::var_os("MAI_RUST_ASIDE_COMMAND").map(Into::into),
    )?
    .ok_or("Aside is disabled")?;
    let browser = AsideBrowser::new(config);
    let result = browser
        .invoke(json!({"action":"tools"}), &CancellationToken::new())
        .await;
    let cleanup = browser.close().await;
    println!("{}", serde_json::to_string_pretty(&result?)?);
    cleanup?;
    Ok(())
}
