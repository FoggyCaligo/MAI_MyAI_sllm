//! Native tool harness. Document operations require no model, network or Python.
use mai_runtime::{
    file_mutations::{register_run_file_tools, RunFiles},
    validate_arguments,
    workspace_tools::{register_workspace_reads, Workspace},
    Registry,
};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};
#[tokio::main]
async fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(args.next().ok_or("root required")?);
    let name = args.next().ok_or("tool name required")?;
    let input: Value = serde_json::from_str(&args.next().ok_or("JSON arguments required")?)
        .map_err(|e| e.to_string())?;
    let workspace = Workspace::new(root)?;
    let run = Arc::new(RunFiles::new(workspace.clone())?);
    let mut tools = Registry::new();
    register_workspace_reads(&mut tools, &workspace)?;
    mai_runtime::web::register_web(&mut tools)?;
    mai_runtime::market::register_market(&mut tools)?;
    register_run_file_tools(&mut tools, &run)?;
    let tool = tools.take(&name).ok_or("unknown document tool")?;
    validate_arguments(&tool.schema.parameters, &input)?;
    let result = (tool.invoke)(input).await;
    run.cleanup()?;
    println!("{}", result?);
    Ok(())
}
