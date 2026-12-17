//! The operations both the command line and the MCP server offer, each returning JSON.

use crate::config::Config;
use crate::discover;
use crate::gcode;
use crate::printer;
use crate::profiles::{self, Library};
use crate::slicer::{self, Request};
use anyhow::{Result, bail};
use serde_json::{Map, Value, json};
use std::path::Path;
use std::time::Duration;

pub fn profiles_sync(cfg: &Config) -> Result<Value> {
    let files = profiles::sync(cfg)?;
    Ok(json!({"orca_version": cfg.orca_version, "vendors": cfg.vendors, "profile_files": files, "dir": cfg.profiles_root()}))
}

pub fn profiles_list(cfg: &Config, kind: &str, filter: Option<&str>, all_printers: bool) -> Result<Value> {
    if !matches!(kind, "machine" | "process" | "filament") {
        bail!("type must be machine, process or filament");
    }
    let lib = Library::load(cfg)?;
    let machine = (!all_printers && kind != "machine").then_some(cfg.machine.as_str());
    let names = lib.list(kind, machine, filter);
    Ok(json!({"type": kind, "for_machine": machine, "count": names.len(), "profiles": names}))
}

pub fn profiles_show(cfg: &Config, name: &str, grep: Option<&str>) -> Result<Value> {
    let lib = Library::load(cfg)?;
    let settings = lib.resolve(name)?;
    let grep = grep.map(str::to_lowercase);
    let picked: Map<String, Value> = settings
        .into_iter()
        .filter(|(k, _)| grep.as_ref().is_none_or(|g| k.to_lowercase().contains(g)))
        .filter(|(_, v)| !matches!(v, Value::String(s) if s.len() > 300))
        .collect();
    Ok(json!({"name": name, "settings": picked}))
}

pub fn slice(cfg: &Config, req: &Request) -> Result<Value> {
    Ok(serde_json::to_value(slicer::slice(cfg, req)?)?)
}

pub fn inspect(path: &Path) -> Result<Value> {
    Ok(serde_json::to_value(gcode::inspect(path)?)?)
}

pub fn printer_info(cfg: &Config) -> Result<Value> {
    printer::info(&discover::host(cfg)?)
}

pub fn printer_status(cfg: &Config, raw: bool) -> Result<Value> {
    let status = printer::raw_status(&discover::host(cfg)?, Duration::from_secs(3))?;
    if raw {
        return Ok(Value::Object(status));
    }
    Ok(printer::summarize(&status))
}

pub fn printer_files(cfg: &Config) -> Result<Value> {
    Ok(serde_json::to_value(printer::files(&discover::host(cfg)?)?)?)
}

/// Uploads a G-code file and, when `start` is set, starts it, refusing while the printer is busy.
pub fn printer_send(cfg: &Config, gcode_path: &Path, start: bool) -> Result<Value> {
    let host = &discover::host(cfg)?;
    if !gcode_path.is_file() {
        bail!("no G-code file at {}", gcode_path.display());
    }
    if start {
        let status = printer::raw_status(host, Duration::from_secs(3))?;
        if let Some(reason) = printer::busy_reason(&status) {
            bail!("not starting: {reason}. Nothing was uploaded.");
        }
    }
    let name = slicer::safe_name(&gcode_path.file_name().unwrap_or_default().to_string_lossy());
    let reply = printer::upload(host, gcode_path, &name)?;
    let mut out = json!({"uploaded": name, "upload_reply": reply, "started": false});
    if start {
        out["started"] = json!(true);
        out["printing"] = json!(printer::start(host, &name)?);
    }
    Ok(out)
}
