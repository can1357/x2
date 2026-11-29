//! Runtime use of an already-populated Bun install cache. Selection consults the importing
//! project's declarations/lockfile, not the package tree of the process working directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use semver::Version;

use super::{Json, Probes, package_json};
use super::super::wyhash::legacy_hash;
use config::{Config, Mode};

mod config;
mod manifest;
mod range;

static CONFIG: LazyLock<Option<Config>> = LazyLock::new(Config::load);
static PROJECTS: LazyLock<Mutex<HashMap<PathBuf, Option<Arc<Config>>>>> = LazyLock::new(Mutex::default);

pub(super) fn force() -> bool { CONFIG.as_ref().is_some_and(|config| config.mode == Mode::Force) }

pub(super) fn package_dir(pass: &mut Probes, specifier: &str, importer: &str) -> Option<PathBuf> {
    let config = CONFIG.as_ref()?;
    if config.mode == Mode::Disabled { return None; }
    let (name, explicit) = split_version(specifier);
    if !valid_name(name) { return None; }
    let mut project = None;
    let mut declared = None;
    let mut lock = None;
    for dir in Path::new(importer).ancestors() {
        if config.mode == Mode::Auto && pass.is_dir(dir.join("node_modules").to_str()?) { return None; }
        if let Some(pkg) = package_json(pass, dir.to_str()?) {
            project.get_or_insert(dir);
            if explicit.is_none() && declared.is_none() && let Some(req) = pkg.dependencies.get(name) {
                declared = Some((dir, req.to_owned()));
            }
        }
        if lock.is_none() && dir.join("bun.lock").is_file() { lock = Some(dir); }
        if dir == config.dir { break; }
    }
    let project = project.unwrap_or_else(|| Path::new(importer));
    let config = {
        let mut projects = super::lock(&PROJECTS);
        if let Some(config) = projects.get(project) {
            config.clone()?
        } else {
            let resolved = config.project(project).map(Arc::new);
            projects.insert(project.to_owned(), resolved.clone());
            resolved?
        }
    };
    if config.mode == Mode::Disabled { return None; }
    let mut request = explicit.or_else(|| declared.as_ref().map(|(_, req)| req.as_str())).unwrap_or("latest");
    if let Some((dir, _)) = declared && let Some(folder) = request.strip_prefix("file:").or_else(|| request.strip_prefix("link:")) {
        return Some(dir.join(folder));
    }
    let name = if let Some(target) = request.strip_prefix("npm:") {
        let (target, version) = split_version(target);
        request = version.unwrap_or("latest");
        target
    } else { name };
    if !valid_name(name) { return None; }
    if let Some(root) = lock && explicit.is_none() {
        let data = Json::parse(&std::fs::read_to_string(root.join("bun.lock")).ok()?)?;
        if let Some(Json::Array(entry)) = data.get("packages")?.get(specifier)
            && let Some(Json::String(resolution)) = entry.first()
            && let Some(value) = resolution.strip_prefix(name)?.strip_prefix('@') {
            if let Some(folder) = value.strip_prefix("workspace:").or_else(|| value.strip_prefix("file:")) { return Some(root.join(folder)); }
            if let Ok(pin) = Version::parse(value) && (request == "latest" || range::Range::parse(request).is_some_and(|r| r.matches(&pin))) {
                return installed(&config, name, &pin);
            }
        }
    }
    let registry = config.registry(name).trim_end_matches('/');
    let name_hash = legacy_hash(name.as_bytes());
    let manifest_path = if registry == config::NPM {
        format!("{name_hash:016x}.npm")
    } else {
        format!("{name_hash:016x}-{:016x}.npm", legacy_hash(registry.as_bytes()))
    };
    let bytes = std::fs::read(config.dir.join(manifest_path)).ok()?;
    let cutoff = if config.minimum_age_ms > 0.0 && !config.excludes.iter().any(|n| n == name) {
        Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs_f64() * 1000.0 - config.minimum_age_ms)
    } else { None };
    let selected = manifest::select(&bytes, name, registry, request, cutoff)?;
    installed(&config, name, &selected)
}

fn installed(config: &Config, name: &str, version: &Version) -> Option<PathBuf> {
    use std::fmt::Write;
    let mut folder = format!("{name}@{}.{}.{}", version.major, version.minor, version.patch);
    if !version.pre.is_empty() { write!(folder, "-{:x}", legacy_hash(version.pre.as_bytes())).ok()?; }
    if !version.build.is_empty() { write!(folder, "+{:016X}", legacy_hash(version.build.as_bytes())).ok()?; }
    // The public registry has no suffix. Other registries get a hostname. Noncanonical
    // origins, repository paths, and long hostnames also carry the full registry URL hash.
    let registry = config.registry(name);
    if registry.trim_end_matches('/') != config::NPM {
        let (scheme, rest) = registry.split_once("://")?;
        if !matches!(scheme, "https" | "http") { return None; }
        let authority = rest.split('/').next()?;
        let (host, port) = authority.split_once(':').map_or((authority, None), |(h, p)| (h, Some(p)));
        if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') { return None; }
        folder.push_str("@@");
        folder.push_str(if host.len() > 32 { &host[..12] } else { host });
        if host.len() > 32 || scheme != "https" || !matches!(port, None | Some("443")) || rest.trim_end_matches('/') != authority {
            write!(folder, "__{:016x}", legacy_hash(registry.as_bytes())).ok()?;
        }
    }
    folder.push_str("@@@1");
    let dir = config.dir.join(folder);
    dir.is_dir().then_some(dir)
}

fn split_version(input: &str) -> (&str, Option<&str>) {
    let start = usize::from(input.starts_with('@'));
    match input[start..].find('@') {
        Some(i) => (&input[..start+i], Some(&input[start+i+1..])),
        None => (input, None),
    }
}

fn valid_name(name: &str) -> bool {
    let part = |s: &str| !s.is_empty() && !s.starts_with('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_~.".contains(&b));
    if let Some(scoped) = name.strip_prefix('@') { scoped.split_once('/').is_some_and(|(scope, name)| part(scope) && part(name)) }
    else { part(name) }
}
