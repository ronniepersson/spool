//! A Model Context Protocol server on stdin/stdout: newline-delimited JSON-RPC 2.0.

use crate::config::Config;
use crate::ops;
use crate::slicer::Request;
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;

const PROTOCOL: &str = "2025-06-18";

fn tools() -> Value {
    json!([
        {
            "name": "list_profiles",
            "description": "List OrcaSlicer profiles of one type for the configured printer. Use it to find exact process and filament names for slice.",
            "inputSchema": {"type": "object", "properties": {
                "type": {"type": "string", "enum": ["machine", "process", "filament"]},
                "filter": {"type": "string", "description": "Case-insensitive substring, e.g. 'petg' or '0.20mm'"},
                "all_printers": {"type": "boolean", "description": "Include profiles meant for other printers"}
            }, "required": ["type"]}
        },
        {
            "name": "show_profile",
            "description": "Show a profile's complete settings, with inheritance resolved. Use grep to find a setting's exact name before overriding it in slice.",
            "inputSchema": {"type": "object", "properties": {
                "name": {"type": "string"},
                "grep": {"type": "string", "description": "Only settings whose name contains this, e.g. 'infill' or 'speed'"}
            }, "required": ["name"]}
        },
        {
            "name": "slice",
            "description": "Slice a 3D model (STL, 3MF, OBJ, STEP) into G-code with OrcaSlicer's engine. Returns the G-code path, the print time and filament estimates, and the key settings actually used: check them against what the user asked for. The model is placed as it is oriented in the file. Unset profiles fall back to the configured defaults.",
            "inputSchema": {"type": "object", "properties": {
                "model_path": {"type": "string", "description": "Absolute path to the model file"},
                "process": {"type": "string", "description": "Process profile name, from list_profiles"},
                "filament": {"type": "string", "description": "Filament profile name, from list_profiles"},
                "machine": {"type": "string", "description": "Printer profile name; normally leave unset"},
                "overrides": {"type": "object", "additionalProperties": {"type": "string"},
                    "description": "Orca setting names to values, e.g. {\"sparse_infill_density\": \"100\", \"wall_loops\": \"6\", \"enable_support\": \"1\"}"}
            }, "required": ["model_path"]}
        },
        {
            "name": "inspect_gcode",
            "description": "Summarize a sliced G-code file: estimated time, layers, height, filament use and key settings.",
            "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}
        },
        {
            "name": "printer_status",
            "description": "The printer's state (idle, printing, paused, finished), temperatures, and the current job's progress, layer and time left.",
            "inputSchema": {"type": "object", "properties": {
                "raw": {"type": "boolean", "description": "Every field the printer reports, unfiltered"}
            }}
        },
        {
            "name": "printer_camera",
            "description": "A picture from the printer's camera, right now: see how a print looks, whether the plate is empty, or what stopped it. Takes a few seconds.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "printer_files",
            "description": "List the G-code files stored on the printer.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "find_printer",
            "description": "Search the local network for the printer, e.g. after its IP address changed, and save the address found. The other printer tools already search on their own when the saved address stops answering; use this to force a search.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "send_to_printer",
            "description": "Upload a G-code file to the printer, and start printing it when start is true. A started print heats and moves a real machine: set start to true only after the user has confirmed this specific print in this conversation. Starting is refused while the printer is busy.",
            "inputSchema": {"type": "object", "properties": {
                "gcode_path": {"type": "string"},
                "start": {"type": "boolean", "description": "Start printing after the upload. Default false."}
            }, "required": ["gcode_path"]}
        }
    ])
}

fn s<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|v| !v.is_empty())
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    s(args, key).ok_or_else(|| anyhow!("missing argument '{key}'"))
}

fn call(name: &str, args: &Value) -> Result<Value> {
    let cfg = Config::load()?;
    let flag = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
    match name {
        "list_profiles" => ops::profiles_list(&cfg, req_str(args, "type")?, s(args, "filter"), flag("all_printers")),
        "show_profile" => ops::profiles_show(&cfg, req_str(args, "name")?, s(args, "grep")),
        "slice" => {
            let overrides = match args.get("overrides") {
                Some(Value::Object(m)) => m
                    .iter()
                    .map(|(k, v)| {
                        let v = match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        (k.clone(), v)
                    })
                    .collect(),
                _ => Vec::new(),
            };
            ops::slice(&cfg, &Request {
                model: PathBuf::from(req_str(args, "model_path")?),
                machine: s(args, "machine").map(String::from),
                process: s(args, "process").map(String::from),
                filament: s(args, "filament").map(String::from),
                overrides,
            })
        }
        "inspect_gcode" => ops::inspect(&PathBuf::from(req_str(args, "path")?)),
        "printer_status" => ops::printer_status(&cfg, flag("raw")),
        "printer_files" => ops::printer_files(&cfg),
        "find_printer" => crate::discover::find_and_save(&mut cfg.clone()),
        "send_to_printer" => ops::printer_send(&cfg, &PathBuf::from(req_str(args, "gcode_path")?), flag("start")),
        other => Err(anyhow!("unknown tool '{other}'")),
    }
}

fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone(); // Notifications get no reply.
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => json!({
            "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "spool", "version": env!("CARGO_PKG_VERSION")},
            "instructions": "spool slices models with OrcaSlicer's engine and drives a Creality printer. Slice, read the returned summary back to the user, and start a print only once they have confirmed it."
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            if name == "printer_camera" {
                let shot = Config::load().and_then(|cfg| crate::camera::base64_jpeg(&cfg));
                return Some(json!({"jsonrpc": "2.0", "id": id, "result": match shot {
                    Ok(data) => json!({"content": [{"type": "image", "data": data, "mimeType": "image/jpeg"}], "isError": false}),
                    Err(e) => json!({"content": [{"type": "text", "text": format!("error: {e:#}")}], "isError": true}),
                }}));
            }
            match call(name, &args) {
                Ok(v) => json!({"content": [{"type": "text", "text": serde_json::to_string_pretty(&v).unwrap()}], "isError": false}),
                Err(e) => json!({"content": [{"type": "text", "text": format!("error: {e:#}")}], "isError": true}),
            }
        }
        _ => {
            return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

pub fn serve() -> Result<()> {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&msg),
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": format!("parse error: {e}")}})),
        };
        if let Some(reply) = reply {
            writeln!(out, "{reply}")?;
            out.flush()?;
        }
    }
    Ok(())
}
