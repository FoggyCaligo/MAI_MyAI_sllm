//! Git updates are pinned during preflight and applied only after the API exits.
use serde::{Deserialize, Serialize};
use std::{path::Path, time::Duration};
use tokio::process::Command;
#[derive(Clone, Serialize, Deserialize)]
pub struct Plan {
    pub before: String,
    pub target: String,
}
async fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let root = dunce::canonicalize(root).map_err(|e| e.to_string())?;
    let mut c = Command::new("git");
    c.arg("-C")
        .arg(&root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(45), c.output())
        .await
        .map_err(|_| "git operation timed out")?
        .map_err(|_| "git executable unavailable")?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed ({})",
            args.first().unwrap_or(&"operation"),
            output.status
        ));
    }
    if output.stdout.len() > 8 * 1024 * 1024 {
        return Err("git response exceeds limit".into());
    }
    Ok(output.stdout)
}
async fn text(root: &Path, args: &[&str]) -> Result<String, String> {
    String::from_utf8(git(root, args).await?)
        .map(|s| s.trim().into())
        .map_err(|_| "git response is not UTF-8".into())
}
async fn unchanged(root: &Path, before: Option<&str>) -> Result<String, String> {
    if text(root, &["branch", "--show-current"]).await? != "dev" {
        return Err("only dev may be updated; restart without update remains available".into());
    }
    git(root, &["diff", "--quiet"]).await?;
    git(root, &["diff", "--cached", "--quiet"]).await?;
    let head = text(root, &["rev-parse", "HEAD"]).await?;
    if before.is_some_and(|b| b != head) {
        return Err("HEAD changed after update preflight".into());
    }
    Ok(head)
}
fn revision(value: &str) -> Result<(), String> {
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        Err("invalid pinned Git revision".into())
    } else {
        Ok(())
    }
}
async fn no_collisions(root: &Path, target: &str) -> Result<(), String> {
    // --no-renames exposes every new destination as A, including renames. Check
    // ignored files too, without recursively scanning multi-GB model folders.
    let additions = git(
        root,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            "--diff-filter=A",
            "-z",
            "HEAD",
            target,
        ],
    )
    .await?;
    for path in additions.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let path = std::str::from_utf8(path).map_err(|_| "non-UTF-8 incoming path")?;
        if std::fs::symlink_metadata(root.join(path)).is_ok() {
            return Err(format!(
                "incoming tracked path collides with a local file: {path}"
            ));
        }
        let mut parent = root.join(path);
        while let Some(next) = parent.parent() {
            if next == root {
                break;
            }
            if let Ok(metadata) = std::fs::symlink_metadata(next) {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(format!(
                        "incoming tracked path has a conflicting local parent: {path}"
                    ));
                }
            }
            parent = next.to_path_buf();
        }
    }
    Ok(())
}
pub async fn preflight(root: &Path) -> Result<Plan, String> {
    let before = unchanged(root, None).await?;
    git(root, &["fetch", "origin", "dev"]).await?;
    let target = text(root, &["rev-parse", "FETCH_HEAD"]).await?;
    revision(&target)?;
    git(root, &["merge-base", "--is-ancestor", &before, &target]).await?;
    no_collisions(root, &target).await?;
    Ok(Plan { before, target })
}
pub async fn apply(root: &Path, plan: &Plan) -> Result<(), String> {
    revision(&plan.before)?;
    revision(&plan.target)?;
    unchanged(root, Some(&plan.before)).await?;
    no_collisions(root, &plan.target).await?;
    git(root, &["merge", "--ff-only", &plan.target]).await?;
    Ok(())
}
pub async fn build(root: &Path, stage: &super::protocol::Stage) -> Result<(), String> {
    let mut c = Command::new("cargo");
    c.args(["build", "--locked", "--manifest-path"])
        .arg(root.join("rust/Cargo.toml"))
        .args(["-p", "mai-web", "--bins", "--target-dir"])
        .arg(&stage.target_dir);
    if stage.release {
        c.arg("--release");
    }
    if let Some(target) = &stage.target {
        c.arg("--target").arg(target);
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("MAI_MEMORY/restart-launcher.log"))
        .map_err(|e| e.to_string())?;
    c.stdin(std::process::Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .kill_on_drop(true);
    let status = tokio::time::timeout(Duration::from_secs(1800), c.status())
        .await
        .map_err(|_| "native rebuild timed out")?
        .map_err(|_| "cargo unavailable for native rebuild")?;
    if !status.success() {
        return Err(format!(
            "native rebuild failed ({status}); no old binary was launched as a fallback"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn run(root: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dunce::canonicalize(root).unwrap())
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }
    fn commit(root: &Path, message: &str) {
        run(root, &["add", "--all"]);
        run(
            root,
            &[
                "-c",
                "user.name=Native Tests",
                "-c",
                "user.email=native@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                message,
            ],
        );
    }
    fn repos() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::path::PathBuf,
        String,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let origin = temp.path().join("origin");
        let local = temp.path().join("local");
        std::fs::create_dir(&origin).unwrap();
        run(&origin, &["init", "--initial-branch=dev"]);
        std::fs::write(origin.join("tracked"), "before").unwrap();
        std::fs::write(origin.join(".gitignore"), "/incoming\n/blocked\n").unwrap();
        commit(&origin, "initial");
        run(&origin, &["branch", "main"]);
        let before = run(&origin, &["rev-parse", "HEAD"]);
        run(
            temp.path(),
            &["clone", origin.to_str().unwrap(), local.to_str().unwrap()],
        );
        (temp, origin, local, before)
    }
    #[tokio::test]
    async fn update_is_pinned_fast_forward_and_preserves_main() {
        let (_temp, origin, local, before) = repos();
        std::fs::write(origin.join("tracked"), "after").unwrap();
        commit(&origin, "next");
        let plan = preflight(&local).await.unwrap();
        assert_eq!(plan.before, before);
        assert_eq!(
            std::fs::read_to_string(local.join("tracked")).unwrap(),
            "before"
        );
        apply(&local, &plan).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(local.join("tracked")).unwrap(),
            "after"
        );
        assert_eq!(run(&local, &["rev-parse", "origin/main"]), before);
        run(&local, &["switch", "--create", "main", "origin/main"]);
        assert!(preflight(&local).await.is_err());
        assert_eq!(run(&local, &["rev-parse", "HEAD"]), before);
    }
    #[tokio::test]
    async fn local_edits_collisions_and_changed_head_are_never_overwritten() {
        let (_temp, origin, local, before) = repos();
        std::fs::write(origin.join("tracked"), "after").unwrap();
        commit(&origin, "next");
        let plan = preflight(&local).await.unwrap();
        std::fs::write(local.join("tracked"), "my edit").unwrap();
        assert!(apply(&local, &plan).await.is_err());
        assert_eq!(run(&local, &["rev-parse", "HEAD"]), before);
        assert_eq!(
            std::fs::read_to_string(local.join("tracked")).unwrap(),
            "my edit"
        );
        run(&local, &["restore", "tracked"]);
        std::fs::write(origin.join("incoming"), "new tracked").unwrap();
        run(&origin, &["add", "-f", "incoming"]);
        commit(&origin, "incoming");
        std::fs::write(local.join("incoming"), "ignored user file").unwrap();
        assert!(preflight(&local).await.is_err());
        assert_eq!(
            std::fs::read_to_string(local.join("incoming")).unwrap(),
            "ignored user file"
        );
        std::fs::remove_file(local.join("incoming")).unwrap();
        std::fs::create_dir(origin.join("blocked")).unwrap();
        std::fs::write(origin.join("blocked/child"), "new child").unwrap();
        run(&origin, &["add", "-f", "blocked/child"]);
        commit(&origin, "nested incoming");
        std::fs::write(local.join("blocked"), "ignored parent file").unwrap();
        assert!(preflight(&local).await.is_err());
        assert_eq!(
            std::fs::read_to_string(local.join("blocked")).unwrap(),
            "ignored parent file"
        );
        std::fs::remove_file(local.join("blocked")).unwrap();
        let plan = preflight(&local).await.unwrap();
        std::fs::write(local.join("local-only"), "work").unwrap();
        commit(&local, "local work");
        assert!(apply(&local, &plan).await.is_err());
        assert!(preflight(&local).await.is_err());
        assert_eq!(
            std::fs::read_to_string(local.join("local-only")).unwrap(),
            "work"
        );
    }
}
