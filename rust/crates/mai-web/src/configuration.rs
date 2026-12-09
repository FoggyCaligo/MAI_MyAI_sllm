//! Shared configuration data for the web server, native manager and installer.
//! Values are never included in Debug output or parser errors.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
pub struct RawSettings {
    pub root: PathBuf,
    pub base: PathBuf,
    pub values: BTreeMap<String, String>,
}
impl RawSettings {
    pub fn load(
        root: &Path,
        environment: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self, String> {
        let root = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
        let base = if root.join("settings.yaml").is_file() {
            root.clone()
        } else if root.join("python/settings.yaml").is_file() {
            root.join("python")
        } else {
            root.clone()
        };
        let environment: BTreeMap<String, String> = environment.into_iter().collect();
        let mut file_values = BTreeMap::new();
        let mut values = BTreeMap::new();
        let yaml = base.join("settings.yaml");
        if yaml.exists() {
            let text = std::fs::read_to_string(&yaml).map_err(|_| "cannot read settings.yaml")?;
            let parsed: serde_yaml::Mapping =
                serde_yaml::from_str(&text).map_err(|_| "invalid settings.yaml")?;
            for (k, v) in parsed {
                let Some(k) = k.as_str() else {
                    return Err("settings.yaml keys must be strings".into());
                };
                let value = match v {
                    serde_yaml::Value::String(s) => s,
                    serde_yaml::Value::Bool(b) => b.to_string(),
                    serde_yaml::Value::Number(n) => n.to_string(),
                    serde_yaml::Value::Null => continue,
                    _ => return Err(format!("setting {k} must be scalar")),
                };
                values.insert(k.to_string(), value);
            }
        }
        for path in [root.join("python/.env"), root.join("rust/.env")] {
            if path.is_file() {
                let source = std::fs::read_to_string(&path)
                    .map_err(|_| "cannot read UTF-8 .env (values omitted)")?;
                let parsed = crate::config_env::parse(&source, &environment, &file_values)?;
                for (k, v) in parsed {
                    file_values.insert(k.clone(), v.clone());
                    values.insert(k, v);
                }
            }
        }
        for (k, v) in environment {
            values.insert(k, v);
        }
        Ok(Self { root, base, values })
    }
    pub fn get(&self, key: &str, default: &str) -> String {
        self.values
            .get(key)
            .cloned()
            .unwrap_or_else(|| default.into())
    }
    pub fn path(&self, key: &str, default: &str) -> PathBuf {
        let p = PathBuf::from(self.get(key, default));
        if p.is_absolute() {
            p
        } else {
            self.base.join(p)
        }
    }
    pub fn data_dir(&self) -> Result<PathBuf, String> {
        let path = if self.values.contains_key("MAI_RUST_CHAT_DB_PATH") {
            self.path("MAI_RUST_CHAT_DB_PATH", "")
        } else {
            self.path("CHAT_DB_PATH", "MAI_MEMORY/chat.sqlite3")
        };
        Ok(path
            .parent()
            .ok_or("chat data directory required")?
            .to_path_buf())
    }
}
