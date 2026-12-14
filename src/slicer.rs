//! Slices a model with OrcaSlicer's command line, from flattened profiles plus overrides.

use crate::config::Config;
use crate::gcode::{self, Summary};
use crate::profiles::{self, Library, Settings};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Request {
    pub model: PathBuf,
    pub machine: Option<String>,
    pub process: Option<String>,
    pub filament: Option<String>,
    pub overrides: Vec<(String, String)>,
}

#[derive(Serialize)]
pub struct Outcome {
    pub gcode: PathBuf,
    pub job_dir: PathBuf,
    pub machine: String,
    pub process: String,
    pub filament: String,
    pub overrides_applied: Vec<String>,
    pub summary: Summary,
}

/// A name the printer's file system and upload URL take as is.
pub fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect()
}

fn prepare(mut s: Settings) -> Settings {
    s.insert("from".into(), Value::String("User".into()));
    s.insert("inherits".into(), Value::String(String::new()));
    s
}

fn write_json(path: &Path, s: &Settings) -> Result<()> {
    std::fs::write(path, serde_json::to_string_pretty(s)?).with_context(|| format!("writing {}", path.display()))
}

pub fn slice(cfg: &Config, req: &Request) -> Result<Outcome> {
    let model = req.model.canonicalize().with_context(|| format!("model {}", req.model.display()))?;
    if !cfg.orca.exists() {
        bail!("OrcaSlicer not found at {}: run `spool config orca <path>`", cfg.orca.display());
    }
    let lib = Library::load(cfg)?;
    let machine_name = req.machine.clone().unwrap_or_else(|| cfg.machine.clone());
    let process_name = req.process.clone().unwrap_or_else(|| cfg.process.clone());
    let filament_name = req.filament.clone().unwrap_or_else(|| cfg.filament.clone());
    let mut machine = prepare(lib.resolve(&machine_name)?);
    let mut process = prepare(lib.resolve(&process_name)?);
    let mut filament = prepare(lib.resolve(&filament_name)?);

    let mut applied = Vec::new();
    for (key, value) in &req.overrides {
        let mut targets = [("process", &mut process), ("filament", &mut filament), ("machine", &mut machine)];
        let target = profiles::set_override(&mut targets, key, value)?;
        applied.push(format!("{target}: {key} = {value}"));
    }

    let stem = safe_name(&model.file_stem().unwrap_or_default().to_string_lossy());
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let job_dir = cfg.jobs_dir().join(format!("{stem}-{stamp}"));
    std::fs::create_dir_all(&job_dir)?;
    let (mp, pp, fp) = (job_dir.join("machine.json"), job_dir.join("process.json"), job_dir.join("filament.json"));
    write_json(&mp, &machine)?;
    write_json(&pp, &process)?;
    write_json(&fp, &filament)?;

    let log_path = job_dir.join("orca.log");
    let log = File::create(&log_path)?;
    let status = Command::new(&cfg.orca)
        .arg("--slice").arg("0")
        .arg("--arrange").arg("1")
        .arg("--orient").arg("0")
        .arg("--outputdir").arg(&job_dir)
        .arg("--load-settings").arg(format!("{};{}", mp.display(), pp.display()))
        .arg("--load-filaments").arg(&fp)
        .arg(&model)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .status()
        .with_context(|| format!("running {}", cfg.orca.display()))?;

    let plate = job_dir.join("plate_1.gcode");
    if !plate.exists() {
        let result = std::fs::read_to_string(job_dir.join("result.json")).ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.get("error_string").and_then(Value::as_str).map(String::from))
            .unwrap_or_default();
        let log_text = std::fs::read_to_string(&log_path).unwrap_or_default();
        let tail: Vec<&str> = log_text.lines().rev().take(15).collect();
        bail!(
            "slicing failed ({status}): {result}\n{}\n(job files in {})",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n"),
            job_dir.display()
        );
    }
    let gcode_path = job_dir.join(format!("{stem}.gcode"));
    std::fs::rename(&plate, &gcode_path)?;
    let job = serde_json::json!({"model": model, "machine": machine_name, "process": process_name,
        "filament": filament_name, "overrides": req.overrides});
    std::fs::write(job_dir.join("job.json"), serde_json::to_string_pretty(&job)?)?;
    let summary = gcode::inspect(&gcode_path)?;
    Ok(Outcome {
        gcode: gcode_path,
        job_dir,
        machine: machine_name,
        process: process_name,
        filament: filament_name,
        overrides_applied: applied,
        summary,
    })
}
