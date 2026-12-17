//! Talks to a Creality printer on stock firmware (K1 family and similar), the way OrcaSlicer's
//! CrealityPrint host does: HTTP on port 80 for /info and uploads, a JSON websocket on port 9999 for the rest.

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

type Ws = WebSocket<TcpStream>;

const WS_PORT: u16 = 9999;
/// Where K1-family firmware keeps uploads, used when the file list does not name the upload.
const GCODE_DIR: &str = "/usr/data/printer_data/gcodes";

fn http() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(300))
        .build()
}

pub fn info(host: &str) -> Result<Value> {
    let body = http()
        .get(&format!("http://{host}/info"))
        .call()
        .with_context(|| format!("printer at {host} did not answer on http://{host}/info"))?
        .into_string()?;
    serde_json::from_str(&body).with_context(|| format!("/info returned no JSON: {body}"))
}

/// /info with short timeouts, for probing addresses during a search.
pub fn info_quick(host: &str) -> Result<Value> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(2))
        .timeout(Duration::from_secs(3))
        .build();
    let body = agent.get(&format!("http://{host}/info")).call()?.into_string()?;
    Ok(serde_json::from_str(&body)?)
}

fn connect(host: &str) -> Result<Ws> {
    let addr = (host, WS_PORT)
        .to_socket_addrs()
        .with_context(|| format!("resolving {host}"))?
        .next()
        .ok_or_else(|| anyhow!("no address for {host}"))?;
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("connecting to {addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let (ws, _) = tungstenite::client(format!("ws://{host}:{WS_PORT}/"), stream)
        .map_err(|e| anyhow!("websocket handshake with {host}:{WS_PORT} failed: {e}"))?;
    ws.get_ref().set_read_timeout(Some(Duration::from_millis(300)))?;
    Ok(ws)
}

fn send(ws: &mut Ws, v: &Value) -> Result<()> {
    ws.send(Message::Text(v.to_string().into())).context("sending to printer")
}

/// Reads messages until `until` passes or `stop` returns true for one.
fn read_until(ws: &mut Ws, dur: Duration, mut stop: impl FnMut(&Value) -> bool) -> Result<()> {
    let end = Instant::now() + dur;
    while Instant::now() < end {
        match ws.read() {
            Ok(Message::Text(t)) => {
                let text: &str = &t;
                match serde_json::from_str::<Value>(text) {
                    Ok(v) => {
                        if v.get("ModeCode").and_then(Value::as_str) == Some("heart_beat") {
                            let _ = ws.send(Message::Text("ok".to_string().into()));
                        } else if stop(&v) {
                            return Ok(());
                        }
                    }
                    Err(_) => {}
                }
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(e) => return Err(anyhow!("printer connection: {e}")),
        }
    }
    Ok(())
}

fn close(mut ws: Ws) {
    let _ = ws.close(None);
    let _ = ws.flush();
}

/// Everything the printer reports in its first seconds, merged into one object.
pub fn raw_status(host: &str, listen: Duration) -> Result<Map<String, Value>> {
    let mut ws = connect(host)?;
    let mut merged = Map::new();
    // K1 firmware sends its whole status first, then changes; stop once the fields that matter are in.
    read_until(&mut ws, listen, |v| {
        if let Some(obj) = v.as_object() {
            for (k, val) in obj {
                merged.insert(k.clone(), val.clone());
            }
        }
        let has = |k: &str| merged.contains_key(k);
        has("state") && has("nozzleTemp") && has("bedTemp0")
            && (merged.get("state").and_then(Value::as_i64) == Some(0)
                || (has("printProgress") && has("layer") && has("TotalLayer") && has("printFileName")))
    })?;
    close(ws);
    if merged.is_empty() {
        bail!("the printer sent no status within {:?}", listen);
    }
    Ok(merged)
}

#[derive(Serialize, Debug)]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub size: Option<u64>,
}

/// The G-code files the printer has, from its reply to reqGcodeFile.
pub fn files(host: &str) -> Result<Vec<FileEntry>> {
    let mut ws = connect(host)?;
    let result = request_files(&mut ws);
    close(ws);
    result
}

fn request_files(ws: &mut Ws) -> Result<Vec<FileEntry>> {
    send(ws, &json!({"method": "get", "params": {"reqGcodeFile": 1}}))?;
    let mut reply = None;
    read_until(ws, Duration::from_secs(8), |v| {
        if v.get("retGcodeFileInfo").is_some() || v.get("retGcodeFileInfo2").is_some() {
            reply = Some(v.clone());
            true
        } else {
            false
        }
    })?;
    let reply = reply.ok_or_else(|| anyhow!("the printer did not send its file list"))?;
    Ok(parse_files(&reply))
}

fn parse_files(reply: &Value) -> Vec<FileEntry> {
    let mut out = Vec::new();
    if let Some(list) = reply.get("retGcodeFileInfo2").and_then(Value::as_array) {
        for f in list {
            if let Some(path) = f.get("path").and_then(Value::as_str) {
                out.push(FileEntry {
                    name: path.rsplit('/').next().unwrap_or(path).to_string(),
                    path: path.to_string(),
                    size: f.get("size").and_then(Value::as_u64),
                });
            }
        }
    } else if let Some(info) = reply.pointer("/retGcodeFileInfo/fileInfo").and_then(Value::as_str) {
        // K1 firmware: "folder:name:size:...;" per file.
        for entry in info.split(';').filter(|e| !e.trim().is_empty()) {
            let mut parts = entry.splitn(3, ':');
            let (Some(folder), Some(name)) = (parts.next(), parts.next()) else { continue };
            let size = parts.next().and_then(|r| r.split(':').next()).and_then(|s| s.parse().ok());
            out.push(FileEntry { path: format!("{folder}/{name}"), name: name.to_string(), size });
        }
    }
    out
}

/// Uploads a G-code file under `remote_name` (already safe for a URL).
pub fn upload(host: &str, path: &Path, remote_name: &str) -> Result<String> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let boundary = format!("----spool{nanos:x}");
    let mut body = Vec::with_capacity(data.len() + 512);
    write!(
        body,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{remote_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )?;
    body.extend_from_slice(&data);
    write!(body, "\r\n--{boundary}--\r\n")?;
    let url = format!("http://{host}/upload/{remote_name}");
    match http()
        .post(&url)
        .set("Content-Type", &format!("multipart/form-data; boundary={boundary}"))
        .send_bytes(&body)
    {
        Ok(r) => Ok(r.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, r)) => bail!("upload to {url} failed: HTTP {code}: {}", r.into_string().unwrap_or_default()),
        Err(e) => Err(anyhow!("upload to {url} failed: {e}")),
    }
}

/// Starts printing an uploaded file. Returns the path the printer was told to print.
pub fn start(host: &str, remote_name: &str) -> Result<String> {
    let mut path = None;
    let deadline = Instant::now() + Duration::from_secs(12);
    while path.is_none() && Instant::now() < deadline {
        let mut ws = connect(host)?;
        let listed = request_files(&mut ws);
        close(ws);
        path = listed?.into_iter().find(|f| f.name == remote_name).map(|f| f.path);
        if path.is_none() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    let path = path.unwrap_or_else(|| format!("{GCODE_DIR}/{remote_name}"));
    let mut ws = connect(host)?;
    send(&mut ws, &json!({"method": "set", "params": {"opGcodeFile": format!("printprt:{path}")}}))?;
    // K1 firmware closes the socket after accepting a start, so errors past this point are expected.
    let _ = read_until(&mut ws, Duration::from_secs(1), |_| true);
    close(ws);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn k1_file_list() {
        let v = json!({"retGcodeFileInfo": {"fileInfo": "/usr/data/printer_data/gcodes:a b.gcode:1234:x;/usr/data/printer_data/gcodes:c.gcode:9:y;"}});
        let f = parse_files(&v);
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].path, "/usr/data/printer_data/gcodes/a b.gcode");
        assert_eq!(f[0].size, Some(1234));
        assert_eq!(f[1].name, "c.gcode");
    }

    fn status(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn refuses_to_start_unless_free() {
        let printing = status(json!({"state": 1, "printFileName": "/usr/data/printer_data/gcodes/a.gcode"}));
        assert_eq!(busy_reason(&printing).unwrap(), "the printer is printing (a.gcode)");
        assert!(busy_reason(&status(json!({"state": 5}))).is_some());
        assert!(busy_reason(&status(json!({"state": 9}))).is_some());
        assert!(busy_reason(&status(json!({}))).is_some());
        assert!(busy_reason(&status(json!({"state": 0}))).is_none());
        assert!(busy_reason(&status(json!({"state": 2}))).is_none());
    }
}

fn num(status: &Map<String, Value>, key: &str) -> Option<f64> {
    match status.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn round1(x: Option<f64>) -> Value {
    x.map_or(Value::Null, |v| json!((v * 10.0).round() / 10.0))
}

/// What the `state` field means. K1 firmware reports 1 while printing; the other values follow Creality's
/// own apps and are less certain, so anything unrecognized counts as busy.
fn state_label(state: Option<i64>) -> &'static str {
    match state {
        Some(0) => "idle",
        Some(1) => "printing",
        Some(2) => "finished",
        Some(4) => "stopped",
        Some(5) => "paused",
        _ => "unknown",
    }
}

pub fn summarize(status: &Map<String, Value>) -> Value {
    let state = status.get("state").and_then(Value::as_i64);
    let label = state_label(state);
    let active = matches!(label, "printing" | "paused");
    let mut out = json!({
        "printer": status.get("hostname").or(status.get("model")),
        "state": label,
        "state_code": state,
        "nozzle_c": round1(num(status, "nozzleTemp")),
        "nozzle_target_c": round1(num(status, "targetNozzleTemp")),
        "bed_c": round1(num(status, "bedTemp0")),
        "bed_target_c": round1(num(status, "targetBedTemp0")),
        "chamber_c": round1(num(status, "boxTemp")),
    });
    if active || label == "finished" {
        let file = status.get("printFileName").and_then(Value::as_str).unwrap_or("");
        out["job"] = json!({
            "file": file.rsplit('/').next().unwrap_or(file),
            "progress_pct": num(status, "printProgress"),
            "layer": num(status, "layer"),
            "total_layers": num(status, "TotalLayer"),
            "elapsed_min": num(status, "printJobTime").map(|s| (s / 60.0).round()),
            "left_min": num(status, "printLeftTime").map(|s| (s / 60.0).round()),
            "speed_mm_s": round1(num(status, "realTimeSpeed")),
            "flow_mm3_s": round1(num(status, "realTimeFlow")),
        });
    }
    if let Some(err) = status.get("err").filter(|e| e.get("errcode").and_then(Value::as_i64).unwrap_or(0) != 0) {
        out["error"] = err.clone();
    }
    out
}

/// Why a new print must not start now, or None when the printer is free.
pub fn busy_reason(status: &Map<String, Value>) -> Option<String> {
    let state = status.get("state").and_then(Value::as_i64);
    match state_label(state) {
        "idle" | "finished" | "stopped" => None,
        "unknown" => Some(format!("the printer reports state {state:?}, which spool does not know as free")),
        label => {
            let file = status.get("printFileName").and_then(Value::as_str).unwrap_or("a job");
            Some(format!("the printer is {label} ({})", file.rsplit('/').next().unwrap_or(file)))
        }
    }
}
