//! Flat `key = value` TOML config (~90 LOC hand-rolled instead of the toml
//! stack: toml, toml_edit, winnow, indexmap, hashbrown, toml_datetime,
//! serde_spanned — 7 crates saved). Only top-level scalars; comments with #.

use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    pub host: String,
    pub sample_interval_ms: u64,
    pub confidence_threshold: f64,
    pub lan_only: bool,
    pub webhook_url: Option<String>,
    pub webhook_token: Option<String>,
    pub device_name: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: 8777,
            host: "0.0.0.0".into(),
            sample_interval_ms: 750,
            confidence_threshold: 0.5,
            lan_only: false,
            webhook_url: None,
            webhook_token: None,
            device_name: "phone".into(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Self {
        let mut cfg = Self::default();
        let Ok(text) = fs::read_to_string(path) else {
            return cfg;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            let val = val.trim();
            match key {
                "port" => cfg.port = parse_int(val).map(|v| v as u16).unwrap_or(cfg.port),
                "host" => cfg.host = parse_str(val),
                "sample_interval_ms" => {
                    cfg.sample_interval_ms = parse_int(val).unwrap_or(cfg.sample_interval_ms)
                }
                "confidence_threshold" => {
                    cfg.confidence_threshold = parse_f64(val).unwrap_or(cfg.confidence_threshold)
                }
                "lan_only" => cfg.lan_only = parse_bool(val).unwrap_or(cfg.lan_only),
                "webhook_url" => cfg.webhook_url = Some(parse_str(val)),
                "webhook_token" => cfg.webhook_token = Some(parse_str(val)),
                "device_name" => cfg.device_name = parse_str(val),
                _ => {}
            }
        }
        cfg
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut out = String::new();
        out.push_str("# cs2afk config — flat key = value, # comments\n");
        out.push_str(&format!("port = {}\n", self.port));
        out.push_str(&format!("host = {}\n", json_escape(&self.host)));
        out.push_str(&format!("sample_interval_ms = {}\n", self.sample_interval_ms));
        out.push_str(&format!("confidence_threshold = {}\n", self.confidence_threshold));
        out.push_str(&format!("lan_only = {}\n", self.lan_only));
        out.push_str(&format!("device_name = {}\n", json_escape(&self.device_name)));
        if let Some(url) = &self.webhook_url {
            out.push_str(&format!("webhook_url = {}\n", json_escape(url)));
        }
        if let Some(tok) = &self.webhook_token {
            out.push_str(&format!("webhook_token = {}\n", json_escape(tok)));
        }
        fs::write(path, out)
    }
}

fn parse_str(v: &str) -> String {
    let v = v.trim();
    if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2)
        || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2)
    {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

fn parse_int(v: &str) -> Option<u64> {
    v.trim().parse().ok()
}

fn parse_f64(v: &str) -> Option<f64> {
    v.trim().parse().ok()
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn json_escape(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join("cs2afk-cfg-test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        let mut cfg = Config::default();
        cfg.port = 9001;
        cfg.lan_only = true;
        cfg.webhook_url = Some("https://ntfy.sh/x".into());
        cfg.save(&path).unwrap();
        let loaded = Config::load(&path);
        assert_eq!(loaded.port, 9001);
        assert!(loaded.lan_only);
        assert_eq!(loaded.webhook_url.as_deref(), Some("https://ntfy.sh/x"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_default() {
        let cfg = Config::load(Path::new("/nonexistent/cs2afk.toml"));
        assert_eq!(cfg.port, 8777);
    }
}