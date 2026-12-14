//! Settings kept in ~/.config/spool/config.json.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    /// OrcaSlicer executable (an AppImage's AppRun, or orca-slicer).
    pub orca: PathBuf,
    /// OrcaSlicer version whose profiles `profiles sync` fetches. Keep it equal to the installed one.
    pub orca_version: String,
    /// Profile vendors to fetch from the OrcaSlicer repository.
    pub vendors: Vec<String>,
    /// The printer's IP address or host name.
    pub printer_host: String,
    /// Default printer (machine) profile.
    pub machine: String,
    /// Default process profile.
    pub process: String,
    /// Default filament profile.
    pub filament: String,
    /// Folders where the live view looks for the model of a print it did not slice itself.
    pub model_dirs: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            orca: home().join("Applications/OrcaSlicer/AppRun"),
            orca_version: "2.5.3".into(),
            vendors: vec!["Creality".into(), "OrcaFilamentLibrary".into()],
            printer_host: String::new(),
            machine: "Creality K1C 0.4 nozzle".into(),
            process: "0.20mm Standard @Creality K1C".into(),
            filament: "Generic PLA @K1C-all".into(),
            model_dirs: vec!["~/3D".into(), "~/Downloads".into()],
        }
    }
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()))
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

pub fn config_path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("spool/config.json")
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join("spool")
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = config_path();
        if !path.exists() {
            let cfg = Config::default();
            cfg.save()?;
            return Ok(cfg);
        }
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path();
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, serde_json::to_string_pretty(self)? + "\n")
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Sets one field by its JSON name.
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        let mut v = serde_json::to_value(&*self)?;
        let obj = v.as_object_mut().unwrap();
        let Some(old) = obj.get(key) else {
            bail!("unknown setting '{key}'; known: {}", obj.keys().cloned().collect::<Vec<_>>().join(", "));
        };
        let new = if old.is_array() {
            serde_json::Value::Array(value.split(',').map(|s| s.trim().into()).collect())
        } else {
            value.into()
        };
        obj.insert(key.into(), new);
        *self = serde_json::from_value(v)?;
        Ok(())
    }

    pub fn profiles_repo(&self) -> PathBuf {
        data_dir().join("orca-profiles")
    }

    pub fn profiles_root(&self) -> PathBuf {
        self.profiles_repo().join("resources/profiles")
    }

    pub fn jobs_dir(&self) -> PathBuf {
        data_dir().join("jobs")
    }

    pub fn host(&self) -> Result<&str> {
        if self.printer_host.trim().is_empty() {
            bail!("no printer set: run `spool config printer_host <ip>`");
        }
        Ok(self.printer_host.trim())
    }
}
