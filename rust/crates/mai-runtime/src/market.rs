//! Public Naver Finance payload adapter; values, units and timestamps are kept.
use crate::{Registry, Tool, ToolSchema};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
fn resolve(payload: &Value) -> Result<Vec<Value>, String> {
    let items = payload
        .pointer("/result/items")
        .and_then(Value::as_array)
        .ok_or("Naver autocomplete items missing")?;
    if items.is_empty() {
        return Err("Naver Finance found no Korean equity for this query".into());
    }
    items.iter().take(5).map(|v|{let code=v["code"].as_str().filter(|s|!s.trim().is_empty()).ok_or("Naver stock code missing")?;let name=v["name"].as_str().filter(|s|!s.trim().is_empty()).ok_or("Naver stock name missing")?;Ok(json!({"code":code,"name":name,"market":v["typeName"],"reuters_code":v["reutersCode"],"url":v["url"]}))}).collect()
}
fn endpoint(code: &str, part: &str) -> String {
    let mut u = reqwest::Url::parse("https://m.stock.naver.com/api/stock/").unwrap();
    u.path_segments_mut()
        .unwrap()
        .pop_if_empty()
        .push(code)
        .push(part);
    u.to_string()
}
fn result(
    query: &str,
    matches: Vec<Value>,
    basic: &Value,
    integration: &Value,
) -> Result<Value, String> {
    let rows = integration["totalInfos"]
        .as_array()
        .ok_or("Naver integration totalInfos missing")?;
    let mut metrics = BTreeMap::new();
    for row in rows {
        if !row.is_object() {
            return Err("Naver metric row must be an object".into());
        }
        if let Some(code) = row["code"].as_str().filter(|v| !v.is_empty()) {
            metrics.insert(code, row["value"].clone());
        }
    }
    let metric = |key: &str| metrics.get(key).cloned().unwrap_or(Value::Null);
    let selected = matches.first().ok_or("empty resolved equity list")?.clone();
    let code = selected["code"].as_str().ok_or("resolved code missing")?;
    let name = basic
        .get("stockName")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .or_else(|| {
            integration
                .get("stockName")
                .filter(|v| !v.is_null() && v.as_str() != Some(""))
        })
        .unwrap_or(&selected["name"]);
    let market = if basic["stockExchangeType"].is_object() {
        basic["stockExchangeType"]["name"].clone()
    } else {
        selected["market"].clone()
    };
    Ok(
        json!({"provider":"naver_finance","query":query,"resolution":{"selected":selected,"matches":matches,"selection_basis":"naver_autocomplete_rank_1"},"stock":{"code":code,"name":name,"market":market},"quote":{"price":basic["closePrice"],"change":basic["compareToPreviousClosePrice"],"change_pct":basic["fluctuationsRatio"],"direction":basic["compareToPreviousPrice"]["name"],"market_status":basic["marketStatus"],"traded_at":basic["localTradedAt"]},"valuation":{"market_cap":metric("marketValue"),"per":metric("per"),"eps":metric("eps"),"forward_per":metric("cnsPer"),"forward_eps":metric("cnsEps"),"pbr":metric("pbr"),"bps":metric("bps"),"dividend_yield":metric("dividendYieldRatio"),"dividend":metric("dividend")},"range_52w":{"high":metric("highPriceOf52Weeks"),"low":metric("lowPriceOf52Weeks")},"foreign_rate":metric("foreignRate"),"source":{"basic":endpoint(code,"basic"),"integration":endpoint(code,"integration")}}),
    )
}
pub async fn market_data(query: &str) -> Result<Value, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 1000 {
        return Err("invalid equity query".into());
    }
    let mut u =
        reqwest::Url::parse("https://m.stock.naver.com/front-api/search/autoComplete").unwrap();
    u.query_pairs_mut()
        .append_pair("query", query)
        .append_pair("target", "stock");
    let matches = resolve(&crate::web::json(u.as_str()).await?)?;
    let code = matches[0]["code"].as_str().unwrap();
    let basic = crate::web::json(&endpoint(code, "basic")).await?;
    let integration = crate::web::json(&endpoint(code, "integration")).await?;
    result(query, matches, &basic, &integration)
}
pub fn register_market(registry: &mut Registry) -> Result<(), String> {
    registry.register(Tool{schema:ToolSchema{name:"market_data".into(),description:"Get structured public Naver Finance data for a Korean listed company or stock code: resolved ticker, quote timestamp/status, PER/PBR/EPS, market cap, dividends and 52-week range. Values and units are preserved exactly; provider failures remain explicit.".into(),parameters:json!({"type":"object","properties":{"query":{"type":"string","minLength":1}},"required":["query"],"additionalProperties":false})},timeout:Duration::from_secs(60),invoke:Arc::new(|args|Box::pin(async move{market_data(args["query"].as_str().ok_or("query required")?).await}))})
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_payloads_preserve_values_units_selection_and_source() {
        let matches = resolve(
            &json!({"result":{"items":[{"code":"000000","name":"테스트","typeName":"KOSDAQ"}]}}),
        )
        .unwrap();
        let r=result("테스트",matches,&json!({"stockName":"테스트","closePrice":"12,345","marketStatus":"CLOSE","localTradedAt":"2026-08-28T15:30:00+09:00"}),&json!({"totalInfos":[{"code":"per","value":"10.25"},{"code":"marketValue","value":"1조 2,345억"}]})).unwrap();
        assert_eq!(r["stock"]["code"], "000000");
        assert_eq!(r["quote"]["price"], "12,345");
        assert_eq!(r["valuation"]["market_cap"], "1조 2,345억");
        assert_eq!(r["valuation"]["per"], "10.25");
        assert!(r["valuation"]["eps"].is_null());
        assert_eq!(
            r["resolution"]["selection_basis"],
            "naver_autocomplete_rank_1"
        );
        assert!(resolve(&json!({"result":{"items":[]}})).is_err());
        assert!(resolve(&json!({"result":{"items":[{}]}})).is_err());
    }
}
