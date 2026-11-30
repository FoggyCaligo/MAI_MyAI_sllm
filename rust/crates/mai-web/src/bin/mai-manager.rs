//! Native installation/lifecycle entry point; root launchers stage this image so
//! Windows can rebuild manager, API and worker executables during restart.
use mai_web::{
    lifecycle::{client::Client, manager},
    owned_processes,
};
use std::{path::PathBuf, time::Duration};
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let action = args.next().ok_or("manager action required")?;
    let mut root = None;
    let mut directory = None;
    let mut external = false;
    let mut resume = false;
    let mut update = false;
    let mut model = "ornith".to_string();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => root = Some(PathBuf::from(args.next().ok_or("root directory required")?)),
            "--directory" => {
                directory = Some(PathBuf::from(
                    args.next().ok_or("staging directory required")?,
                ))
            }
            "--external-llama" => external = true,
            "--resume" => resume = true,
            "--update" => update = true,
            "--model" => model = args.next().ok_or("--model requires ornith or gemma")?,
            _ => return Err("unknown native manager argument".into()),
        }
    }
    let root = std::fs::canonicalize(root.ok_or("--root is required")?)?;
    match action.as_str() {
        "install" | "install-model" | "resolve-runtime" | "update-runtime" => {
            let settings = mai_web::configuration::RawSettings::load(&root, std::env::vars())?;
            let shutdown = owned_processes::signals()?;
            let operation = async {
                match action.as_str() {
                    "resolve-runtime" => mai_web::install::resolve_manifest(&settings).await,
                    "update-runtime" => mai_web::install::install_runtime(&settings, true).await,
                    "install-model" => mai_web::install::install_model(&settings, &model).await,
                    _ => {
                        mai_web::install::install_runtime(&settings, false).await?;
                        mai_web::install::install_model(&settings, &model).await
                    }
                }
            };
            tokio::select! {_=shutdown.cancelled()=>return Err("asset installation cancelled".into()),result=operation=>result?}
        }
        "stage" => manager::stage(&root, &directory.ok_or("--directory is required")?).await?,
        "supervise" => {
            let stage = manager::load_stage()?;
            let shutdown = owned_processes::signals()?;
            match manager::supervise(&root, stage, external, shutdown, resume).await {
                Ok(true) => std::process::exit(75),
                Ok(false) => {}
                Err(e) => return Err(e.into()),
            }
        }
        "restart" => {
            let client = Client::new(manager::load_connection(&root)?)?;
            let run = uuid::Uuid::new_v4().to_string();
            let receipt = client.prepare(&run, update).await?;
            client.handoff(&run, &receipt, true).await?;
            eprintln!("재시작 인계 완료. 새 서버의 준비 완료를 기다립니다.");
            let result = tokio::time::timeout(Duration::from_secs(2100), async {
                loop {
                    if let Ok(value) = manager::read_record(&root, &receipt.request_id) {
                        match value["status"].as_str() {
                            Some("completed") if value["result_confirmed"] == true => {
                                return Ok::<_, String>(value)
                            }
                            Some("failed") => {
                                return Err(value["error"]
                                    .as_str()
                                    .unwrap_or("native restart failed")
                                    .to_string())
                            }
                            _ => {}
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            })
            .await
            .map_err(|_| "restart completion timed out; inspect MAI_MEMORY/restart.log")??;
            println!("{}", result);
        }
        "status" => {
            let client = Client::new(manager::load_connection(&root)?)?;
            println!("{}", client.status().await?);
        }
        "stop" => {
            let client = Client::new(manager::load_connection(&root)?)?;
            client.stop().await?;
            tokio::time::timeout(Duration::from_secs(100), async {
                while root.join("MAI_MEMORY/rust-manager.json").exists() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .map_err(|_| "native manager shutdown timed out")?;
            println!("MAI Rust 종료 완료.");
        }
        _ => {
            return Err(
                "usage: mai-manager stage|supervise|restart|stop|status --root DIRECTORY".into(),
            )
        }
    }
    Ok(())
}
