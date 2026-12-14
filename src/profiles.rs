//! OrcaSlicer's printer, process and filament profiles, read from the JSON files in its repository and
//! flattened along their `inherits` chains, so the CLI gets complete settings without Orca's own preset store.

use crate::config::Config;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

pub type Settings = Map<String, Value>;

pub struct Library {
    by_name: HashMap<String, Settings>,
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            walk(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "json") {
            out.push(path);
        }
    }
    Ok(())
}

impl Library {
    pub fn load(cfg: &Config) -> Result<Library> {
        let root = cfg.profiles_root();
        if !root.is_dir() {
            bail!("no profiles at {}: run `spool profiles sync`", root.display());
        }
        let mut files = Vec::new();
        walk(&root, &mut files)?;
        files.sort();
        let mut by_name = HashMap::new();
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else { continue };
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&text) else { continue };
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                by_name.entry(name.to_string()).or_insert(obj);
            }
        }
        Ok(Library { by_name })
    }

    /// The complete settings of a profile, its ancestors' values overridden by its own.
    pub fn resolve(&self, name: &str) -> Result<Settings> {
        self.resolve_depth(name, 0)
    }

    fn resolve_depth(&self, name: &str, depth: usize) -> Result<Settings> {
        if depth > 32 {
            bail!("profile '{name}' inherits in a loop");
        }
        let own = self
            .by_name
            .get(name)
            .ok_or_else(|| anyhow!("unknown profile '{name}'{}", self.suggest(name)))?;
        let mut merged = match own.get("inherits").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(parent) => self.resolve_depth(parent, depth + 1)?,
            None => Settings::new(),
        };
        for (k, v) in own {
            merged.insert(k.clone(), v.clone());
        }
        merged.remove("inherits");
        Ok(merged)
    }

    fn suggest(&self, name: &str) -> String {
        let words: Vec<String> = name.to_lowercase().split_whitespace().map(String::from).collect();
        let mut hits: Vec<(usize, &String)> = self
            .by_name
            .keys()
            .map(|n| {
                let l = n.to_lowercase();
                (words.iter().filter(|w| l.contains(w.as_str())).count(), n)
            })
            .filter(|(score, _)| *score > 0)
            .collect();
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        if hits.is_empty() {
            return String::new();
        }
        let names: Vec<&str> = hits.iter().take(6).map(|(_, n)| n.as_str()).collect();
        format!("; close matches: {}", names.join(" | "))
    }

    /// Selectable profiles of a type ("machine", "process" or "filament"), only those meant for `machine`
    /// when one is given, filtered by a case-insensitive substring.
    pub fn list(&self, kind: &str, machine: Option<&str>, filter: Option<&str>) -> Vec<String> {
        let filter = filter.map(str::to_lowercase);
        let mut names: Vec<String> = self
            .by_name
            .iter()
            .filter(|(_, own)| own.get("type").and_then(Value::as_str) == Some(kind))
            .filter(|(_, own)| own.get("instantiation").and_then(Value::as_str) != Some("false"))
            .filter(|(name, _)| filter.as_ref().is_none_or(|f| name.to_lowercase().contains(f)))
            .filter(|(name, _)| {
                let Some(machine) = machine else { return true };
                let Ok(full) = self.resolve(name) else { return false };
                match full.get("compatible_printers").and_then(Value::as_array) {
                    Some(list) if !list.is_empty() => list.iter().any(|p| p.as_str() == Some(machine)),
                    _ => true,
                }
            })
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }
}

/// Fetches the profile JSON of the configured vendors from the OrcaSlicer repository, at the configured version.
pub fn sync(cfg: &Config) -> Result<usize> {
    let repo = cfg.profiles_repo();
    if repo.exists() {
        std::fs::remove_dir_all(&repo).with_context(|| format!("removing {}", repo.display()))?;
    }
    std::fs::create_dir_all(repo.parent().unwrap())?;
    let tag = format!("v{}", cfg.orca_version.trim_start_matches('v'));
    let run = |args: &[&str]| -> Result<()> {
        let out = Command::new("git").args(args).output().context("running git")?;
        if !out.status.success() {
            bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    };
    let repo_s = repo.to_string_lossy().to_string();
    run(&[
        "clone", "--quiet", "--depth", "1", "--filter=blob:none", "--sparse", "--branch", &tag,
        "https://github.com/OrcaSlicer/OrcaSlicer.git", &repo_s,
    ])?;
    let mut args = vec!["-C".to_string(), repo_s.clone(), "sparse-checkout".into(), "set".into(), "--no-cone".into()];
    for v in &cfg.vendors {
        args.push(format!("/resources/profiles/{v}.json"));
        args.push(format!("/resources/profiles/{v}/**/*.json"));
    }
    run(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    let mut files = Vec::new();
    walk(&cfg.profiles_root(), &mut files)?;
    Ok(files.len())
}

/// Sets `key` to `value` in the first of `targets` that has the key, keeping the shape Orca expects: an array
/// stays an array (one value per extruder), and a percentage keeps its % sign. Returns the target's name.
pub fn set_override(targets: &mut [(&str, &mut Settings)], key: &str, value: &str) -> Result<String> {
    for (name, settings) in targets.iter_mut() {
        let Some(old) = settings.get(key) else { continue };
        let sample = match old {
            Value::Array(a) => a.first().and_then(Value::as_str).unwrap_or(""),
            other => other.as_str().unwrap_or(""),
        };
        let mut value = value.trim().to_string();
        if sample.ends_with('%') && !value.ends_with('%') {
            value.push('%');
        }
        let new = match old {
            Value::Array(a) => Value::Array(vec![Value::String(value); a.len().max(1)]),
            _ => Value::String(value),
        };
        settings.insert(key.to_string(), new);
        return Ok(name.to_string());
    }
    let needle = key.to_lowercase();
    let mut similar: Vec<&String> = targets
        .iter()
        .flat_map(|(_, s)| s.keys())
        .filter(|k| needle.split('_').filter(|w| w.len() > 2).any(|w| k.contains(w)))
        .collect();
    similar.sort();
    similar.dedup();
    similar.truncate(15);
    bail!(
        "no setting named '{key}'{}",
        if similar.is_empty() { String::new() } else { format!("; similar: {}", similar.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")) }
    )
}
