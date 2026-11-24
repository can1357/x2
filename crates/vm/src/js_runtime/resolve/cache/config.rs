use std::collections::HashMap;
use std::path::{Path, PathBuf};

use toml::Value;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Mode { #[default] Auto, Fallback, Force, Disabled }

#[derive(Clone, Default)]
pub(super) struct Config {
    pub dir: PathBuf,
    pub mode: Mode,
    pub minimum_age_ms: f64,
    pub excludes: Vec<String>,
    registry: Option<String>,
    scopes: HashMap<String, String>,
    npm_registry: Option<String>,
    npm_scopes: HashMap<String, String>,
}

pub(super) const NPM: &str = "https://registry.npmjs.org";

impl Config {
    pub fn load() -> Option<Self> {
        let env_dir = |key| std::env::var_os(key).filter(|s| !s.is_empty()).map(PathBuf::from);
        let home = std::env::home_dir();
        let cwd = std::env::current_dir().ok()?;
        let mut config = Self::default();
        if let Some(home) = &home { config.npmrc(&home.join(".npmrc"))?; }
        config.npmrc(&cwd.join(".npmrc"))?;
        if let Some(global) = env_dir("XDG_CONFIG_HOME").or_else(|| home.clone()) {
            config.read(&global.join(".bunfig.toml"))?;
        }
        config.read(&cwd.join("bunfig.toml"))?;
        if let Some(dir) = env_dir("BUN_INSTALL_CACHE_DIR") { config.dir = dir; }
        if config.dir.as_os_str().is_empty() {
            config.dir = env_dir("BUN_INSTALL").or_else(|| Some(home?.join(".bun")))?.join("install/cache");
        }
        if let Ok(url) = std::env::var("BUN_CONFIG_REGISTRY").or_else(|_| std::env::var("npm_config_registry")) { config.registry = Some(url); }
        Some(config)
    }

    pub fn registry(&self, name: &str) -> &str {
        name.strip_prefix('@').and_then(|n| n.split_once('/'))
            .and_then(|(scope, _)| self.scopes.get(scope).or_else(|| self.npm_scopes.get(scope)))
            .or(self.registry.as_ref()).or(self.npm_registry.as_ref()).map_or(NPM, String::as_str)
    }

    /// A package manager opened for an external project overlays that project's configuration.
    pub fn project(&self, dir: &Path) -> Option<Self> {
        let mut config = self.clone();
        config.npmrc(&dir.join(".npmrc"))?;
        config.read(&dir.join("bunfig.toml"))?;
        if let Some(cache) = std::env::var_os("BUN_INSTALL_CACHE_DIR").filter(|s| !s.is_empty()) { config.dir = cache.into(); }
        Some(config)
    }

    fn npmrc(&mut self, path: &Path) -> Option<()> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(()),
            Err(_) => return None,
        };
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let key = key.trim();
            let url = value.trim().trim_matches(['\'', '"']);
            if key == "registry" { self.npm_registry = Some(url.to_owned()); }
            else if let Some(scope) = key.strip_prefix('@').and_then(|s| s.strip_suffix(":registry")) {
                self.npm_scopes.insert(scope.to_owned(), url.to_owned());
            }
        }
        Some(())
    }

    fn read(&mut self, path: &Path) -> Option<()> {
        let contents = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(()),
            Err(_) => return None,
        };
        let doc: toml::Table = contents.parse().ok()?;
        let Some(install) = doc.get("install") else { return Some(()); };
        if install.get("security").and_then(|s| s.get("scanner")).is_some() { return None; }
        if let Some(auto) = install.get("auto") {
            self.mode = match (auto.as_bool(), auto.as_str()) {
                (Some(false), _) | (_, Some("disable")) => Mode::Disabled,
                (Some(true), _) | (_, Some("fallback")) => Mode::Fallback,
                (_, Some("force")) => Mode::Force,
                (_, Some("auto")) => Mode::Auto,
                _ => return None,
            };
        }
        if let Some(cache) = install.get("cache") {
            if cache.as_bool() == Some(false) || ["disable", "disableManifest"].iter().any(|k| cache.get(*k).and_then(Value::as_bool) == Some(true)) { return None; }
            if let Some(dir) = cache.as_str().or_else(|| cache.get("dir")?.as_str()) { self.dir = path.parent()?.join(dir); }
        }
        if let Some(age) = install.get("minimumReleaseAge") { self.minimum_age_ms = seconds(age)? * 1000.0; }
        if let Some(names) = install.get("minimumReleaseAgeExcludes") {
            self.excludes = names.as_array()?.iter().map(|name| Some(name.as_str()?.to_owned())).collect::<Option<_>>()?;
        }
        let url = |v: &Value| v.as_str().or_else(|| v.get("url")?.as_str()).map(str::to_owned);
        if let Some(v) = install.get("registry") { self.registry = Some(url(v)?); }
        if let Some(scopes) = install.get("scopes") {
            for (k, v) in scopes.as_table()? { self.scopes.insert(k.trim_start_matches('@').to_owned(), url(v)?); }
        }
        Some(())
    }
}

fn seconds(v: &Value) -> Option<f64> {
    let seconds = match v {
        Value::Integer(n) => *n as f64,
        Value::Float(n) => *n,
        Value::String(s) => {
            let end = s.bytes().position(|c| !c.is_ascii_digit() && c != b'.').unwrap_or(s.len());
            let scale = match s[end..].trim_start() {
                "" | "s" | "sec" | "secs" | "second" | "seconds" => 1.,
                "m" | "min" | "mins" | "minute" | "minutes" => 60.,
                "h" | "hr" | "hrs" | "hour" | "hours" => 3600.,
                "d" | "day" | "days" => 86400.,
                "w" | "week" | "weeks" => 604800.,
                _ => return None,
            };
            s[..end].parse::<f64>().ok()? * scale
        }
        _ => return None,
    };
    (seconds.is_finite() && seconds >= 0.).then_some(seconds)
}
