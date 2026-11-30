//! Python-compatible chat storage. Unknown schemas are never overwritten.
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}
impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let store = Self { path };
        let mut db = store.connect()?;
        let tx = db.transaction().map_err(|e| e.to_string())?;
        let current = columns(&tx, "web_chat_messages")?;
        let known = names(&["id", "db_id", "session_id", "role", "content", "created_at"]);
        let old = names(&[
            "id",
            "auth_user_id",
            "session_id",
            "role",
            "content",
            "created_at",
        ]);
        if current.is_empty() {
            let legacy = columns(&tx, "chat_messages")?;
            if legacy == known || legacy == old {
                tx.execute_batch("ALTER TABLE chat_messages RENAME TO web_chat_messages")
                    .map_err(|e| e.to_string())?;
            }
        }
        let mut current = columns(&tx, "web_chat_messages")?;
        if current == old {
            tx.execute_batch("ALTER TABLE web_chat_messages RENAME COLUMN auth_user_id TO db_id")
                .map_err(|e| e.to_string())?;
            current = known.clone();
        }
        if current == known {
            tx.execute_batch("ALTER TABLE web_chat_messages ADD COLUMN metadata_json TEXT")
                .map_err(|e| e.to_string())?;
            current.insert("metadata_json".into());
        }
        let mut expected = known;
        expected.insert("metadata_json".into());
        if !current.is_empty() && current != expected {
            return Err("unsupported web_chat_messages schema; database was not changed".into());
        }
        tx.execute_batch("CREATE TABLE IF NOT EXISTS web_chat_messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, db_id TEXT NOT NULL, session_id TEXT NOT NULL,
            role TEXT NOT NULL CHECK(role IN ('user','assistant')), content TEXT NOT NULL,
            created_at REAL NOT NULL, metadata_json TEXT);
            CREATE INDEX IF NOT EXISTS idx_web_chat_messages_db_session ON web_chat_messages(db_id,session_id,id);
            CREATE TABLE IF NOT EXISTS rust_chat_jobs(id TEXT PRIMARY KEY,db_id TEXT NOT NULL,session_id TEXT NOT NULL,snapshot TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS rust_preferences(key TEXT PRIMARY KEY,value TEXT NOT NULL);") .map_err(|e|e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(store)
    }
    fn connect(&self) -> Result<Connection, String> {
        let db = Connection::open(&self.path).map_err(|e| e.to_string())?;
        db.busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        Ok(db)
    }
    pub fn migrate_identity(&self, login: &str, owner: &str) -> Result<(), String> {
        if login != owner {
            self.connect()?
                .execute(
                    "UPDATE web_chat_messages SET db_id=?1 WHERE db_id=?2",
                    params![owner, login],
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    pub fn messages(
        &self,
        owner: &str,
        session: &str,
        limit: Option<usize>,
        exclude_errors: bool,
    ) -> Result<Vec<Value>, String> {
        let db = self.connect()?;
        let mut stmt=db.prepare("SELECT role,content,created_at,metadata_json FROM (SELECT id,role,content,created_at,metadata_json FROM web_chat_messages WHERE db_id=?1 AND session_id=?2 AND (?4=0 OR metadata_json IS NULL OR json_extract(metadata_json,'$.kind') IS NOT 'error') ORDER BY id DESC LIMIT ?3) ORDER BY id").map_err(|e|e.to_string())?;
        let rows = stmt
            .query_map(
                params![
                    owner,
                    session,
                    limit.map(|n| n as i64).unwrap_or(-1),
                    exclude_errors
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, f64>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .map_err(|e| e.to_string())?;
        rows.map(|r| {
            let (role, content, created, meta) = r.map_err(|e| e.to_string())?;
            let mut v = json!({"role":role,"content":content,"created_at":created});
            if let Some(meta) = meta {
                let m: Value = serde_json::from_str(&meta).map_err(|e| e.to_string())?;
                if !m.is_object() {
                    return Err("invalid persisted message metadata".into());
                }
                v["metadata"] = m;
            }
            Ok(v)
        })
        .collect()
    }
    pub fn append(
        &self,
        owner: &str,
        session: &str,
        role: &str,
        content: &str,
        metadata: Option<&Value>,
        created: f64,
    ) -> Result<(), String> {
        if owner.is_empty()
            || session.is_empty()
            || content.is_empty()
            || !matches!(role, "user" | "assistant")
        {
            return Err("invalid chat row".into());
        }
        self.connect()?.execute("INSERT INTO web_chat_messages(db_id,session_id,role,content,created_at,metadata_json) VALUES (?1,?2,?3,?4,?5,?6)",params![owner,session,role,content,created,metadata.map(Value::to_string)]).map_err(|e|e.to_string())?;
        Ok(())
    }
    pub fn clear(&self, owner: &str, session: &str) -> Result<bool, String> {
        Ok(self
            .connect()?
            .execute(
                "DELETE FROM web_chat_messages WHERE db_id=?1 AND session_id=?2",
                params![owner, session],
            )
            .map_err(|e| e.to_string())?
            > 0)
    }
    pub fn save_job(
        &self,
        owner: &str,
        session: &str,
        id: &str,
        snapshot: &Value,
    ) -> Result<(), String> {
        self.connect()?.execute("INSERT INTO rust_chat_jobs(id,db_id,session_id,snapshot) VALUES (?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET snapshot=excluded.snapshot",params![id,owner,session,snapshot.to_string()]).map_err(|e|e.to_string())?;
        Ok(())
    }
    pub fn recover_jobs(&self) -> Result<Vec<(String, String, String, Value)>, String> {
        let mut db = self.connect()?;
        let tx = db.transaction().map_err(|e| e.to_string())?;
        let rows = {
            let mut s = tx
                .prepare("SELECT id,db_id,session_id,snapshot FROM rust_chat_jobs WHERE json_extract(snapshot,'$.status') IN ('pending','running') OR json_extract(snapshot,'$.memory_update.status')='pending'")
                .map_err(|e| e.to_string())?;
            let rows = s
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        let mut result = Vec::new();
        for (id, owner, session, raw) in rows {
            let mut v: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
            if matches!(v["status"].as_str(), Some("pending" | "running")) {
                v["status"] = json!("failed");
                v["response"] = Value::Null;
                v["error"] = json!("server restarted during execution; operation was not replayed");
                v["updated_at"] = json!(crate::now());
            }
            if v["memory_update"]["status"] == "pending" {
                v["memory_update"] = json!({"status":"failed","error":"server restarted before memory update completed"});
            }
            tx.execute(
                "UPDATE rust_chat_jobs SET snapshot=?1 WHERE id=?2",
                params![v.to_string(), id],
            )
            .map_err(|e| e.to_string())?;
            result.push((id, owner, session, v));
        }
        // Keep a bounded live cache; older snapshots remain available on demand.
        let rows = {
            let mut s=tx.prepare("SELECT id,db_id,session_id,snapshot FROM (SELECT rowid AS ord,id,db_id,session_id,snapshot FROM rust_chat_jobs ORDER BY rowid DESC LIMIT 64) ORDER BY ord").map_err(|e|e.to_string())?;
            let rows = s
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };
        result.clear();
        for (id, owner, session, raw) in rows {
            result.push((
                id,
                owner,
                session,
                serde_json::from_str(&raw).map_err(|e| e.to_string())?,
            ));
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(result)
    }
    pub fn job(&self, owner: &str, id: &str) -> Result<Option<Value>, String> {
        let raw: Option<String> = self
            .connect()?
            .query_row(
                "SELECT snapshot FROM rust_chat_jobs WHERE id=?1 AND db_id=?2",
                params![id, owner],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        raw.map(|v| serde_json::from_str(&v).map_err(|e| e.to_string()))
            .transpose()
    }
    pub fn preference(&self, key: &str) -> Result<Option<String>, String> {
        self.connect()?
            .query_row(
                "SELECT value FROM rust_preferences WHERE key=?1",
                [key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())
    }
    pub fn set_preference(&self, key: &str, value: &str) -> Result<(), String> {
        self.connect()?.execute("INSERT INTO rust_preferences(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value]).map_err(|e|e.to_string())?;
        Ok(())
    }
}
fn names(v: &[&str]) -> HashSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}
fn columns(db: &Connection, table: &str) -> Result<HashSet<String>, String> {
    let mut s = db
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| e.to_string())?;
    let rows = s.query_map([], |r| r.get(1)).map_err(|e| e.to_string())?;
    rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
}

/// Original Python browser lockout schema, stored in the configured log DB.
#[derive(Clone)]
pub struct LoginLimiter {
    path: PathBuf,
}
impl LoginLimiter {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let limiter = Self { path };
        let db = limiter.connect()?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS login_browser_attempts(browser_session_hash TEXT PRIMARY KEY,failures INTEGER NOT NULL,locked_until REAL)").map_err(|e|e.to_string())?;
        if columns(&db, "login_browser_attempts")?
            != names(&["browser_session_hash", "failures", "locked_until"])
        {
            return Err("unsupported login lockout schema".into());
        }
        Ok(limiter)
    }
    fn connect(&self) -> Result<Connection, String> {
        let db = Connection::open(&self.path).map_err(|e| e.to_string())?;
        db.busy_timeout(Duration::from_secs(10))
            .map_err(|e| e.to_string())?;
        Ok(db)
    }
    fn digest(token: &str) -> Result<String, String> {
        use sha2::{Digest, Sha256};
        if token.len() < 32 || token.len() > 256 || !token.is_ascii() {
            return Err("valid pre-auth browser session required".into());
        }
        Ok(format!("{:x}", Sha256::digest(token.as_bytes())))
    }
    pub fn remaining(&self, token: &str, timestamp: f64) -> Result<u64, String> {
        let hash = Self::digest(token)?;
        let db = self.connect()?;
        let until: Option<Option<f64>> = db
            .query_row(
                "SELECT locked_until FROM login_browser_attempts WHERE browser_session_hash=?1",
                [&hash],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        match until.flatten() {
            Some(until) if until > timestamp => Ok((until - timestamp).ceil() as u64),
            Some(_) => {
                db.execute(
                    "DELETE FROM login_browser_attempts WHERE browser_session_hash=?1",
                    [hash],
                )
                .map_err(|e| e.to_string())?;
                Ok(0)
            }
            None => Ok(0),
        }
    }
    pub fn failed(&self, token: &str, timestamp: f64) -> Result<u64, String> {
        let hash = Self::digest(token)?;
        let mut db = self.connect()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let previous:Option<(u64,Option<f64>)>=tx.query_row("SELECT failures,locked_until FROM login_browser_attempts WHERE browser_session_hash=?1",[&hash],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(|e|e.to_string())?;
        if let Some((_, Some(until))) = previous {
            if until > timestamp {
                return Ok((until - timestamp).ceil() as u64);
            }
        }
        let failures = previous
            .filter(|(_, until)| until.is_none())
            .map(|(n, _)| n)
            .unwrap_or(0)
            + 1;
        let until = (failures >= 10).then_some(timestamp + 3600.0);
        tx.execute("INSERT INTO login_browser_attempts(browser_session_hash,failures,locked_until)VALUES(?1,?2,?3) ON CONFLICT(browser_session_hash)DO UPDATE SET failures=excluded.failures,locked_until=excluded.locked_until",params![hash,failures,until]).map_err(|e|e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(if until.is_some() { 3600 } else { 0 })
    }
    pub fn succeeded(&self, token: &str) -> Result<(), String> {
        self.connect()?
            .execute(
                "DELETE FROM login_browser_attempts WHERE browser_session_hash=?1",
                [Self::digest(token)?],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn login_lockouts_persist_expire_and_never_store_browser_nonce() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("login.db");
        let token = "01234567890123456789012345678901";
        let limiter = LoginLimiter::open(&path).unwrap();
        for _ in 0..9 {
            assert_eq!(limiter.failed(token, 1000.0).unwrap(), 0);
        }
        assert_eq!(limiter.failed(token, 1000.0).unwrap(), 3600);
        drop(limiter);
        let limiter = LoginLimiter::open(&path).unwrap();
        assert_eq!(limiter.remaining(token, 1100.0).unwrap(), 3500);
        assert_eq!(limiter.failed(token, 1100.0).unwrap(), 3500);
        let db = Connection::open(&path).unwrap();
        let stored: String = db
            .query_row(
                "SELECT browser_session_hash FROM login_browser_attempts",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(stored, token);
        assert_eq!(stored.len(), 64);
        assert_eq!(limiter.remaining(token, 4600.0).unwrap(), 0);
        assert_eq!(limiter.failed(token, 4601.0).unwrap(), 0);
        limiter.succeeded(token).unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM login_browser_attempts", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert!(limiter.failed("short", 5000.0).is_err());
    }
    #[test]
    fn migrates_known_python_schema_and_preserves_unknown_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("chat.db");
        let db = Connection::open(&p).unwrap();
        db.execute_batch("CREATE TABLE chat_messages(id INTEGER PRIMARY KEY,auth_user_id TEXT,session_id TEXT,role TEXT,content TEXT,created_at REAL);INSERT INTO chat_messages VALUES(1,'old','s','user','한글',1.0);").unwrap();
        let s = Store::open(&p).unwrap();
        s.migrate_identity("old", "stable").unwrap();
        s.append(
            "stable",
            "s",
            "assistant",
            "답변",
            Some(&json!({"tools":[]})),
            2.0,
        )
        .unwrap();
        assert_eq!(s.messages("stable", "s", None, false).unwrap().len(), 2);
        drop(s);
        let s = Store::open(p).unwrap();
        assert_eq!(s.messages("other", "s", None, false).unwrap().len(), 0);
        assert_eq!(
            s.messages("stable", "s", Some(1), false).unwrap()[0]["content"],
            "답변"
        );
        assert!(s.clear("stable", "s").unwrap());
        assert!(s.messages("stable", "s", None, false).unwrap().is_empty());
    }
    #[test]
    fn unknown_table_is_untouched_and_invalid_web_schema_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.db");
        let db = Connection::open(&p).unwrap();
        db.execute_batch(
            "CREATE TABLE chat_messages(private TEXT);INSERT INTO chat_messages VALUES('keep')",
        )
        .unwrap();
        Store::open(&p).unwrap();
        assert_eq!(
            db.query_row("SELECT private FROM chat_messages", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "keep"
        );
        let p = dir.path().join("bad.db");
        let db = Connection::open(&p).unwrap();
        db.execute_batch("CREATE TABLE web_chat_messages(secret TEXT)")
            .unwrap();
        assert!(Store::open(p).is_err());
        assert_eq!(
            columns(&db, "web_chat_messages").unwrap(),
            names(&["secret"])
        );
    }
    #[test]
    fn interrupted_jobs_are_not_replayed_and_completed_results_survive() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("c")).unwrap();
        s.save_job(
            "u",
            "s",
            "1",
            &json!({"status":"running","response":{"answer":"partial"}}),
        )
        .unwrap();
        s.save_job("u","s","2",&json!({"status":"completed","response":{"answer":"done"},"memory_update":{"status":"pending"}})).unwrap();
        let rows = s.recover_jobs().unwrap();
        assert_eq!(rows[0].3["status"], "failed");
        assert!(rows[0].3["response"].is_null());
        assert_eq!(rows[1].3["response"]["answer"], "done");
        assert_eq!(rows[1].3["memory_update"]["status"], "failed");
    }
}
