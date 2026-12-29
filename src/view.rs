//! What a live view of the print needs: the printer's status, plus the model being printed as a mesh.
//!
//! The printer does not hand out the G-code it is printing, so the model is found by name: a job spool
//! sliced (its job.json names the model), or a model file whose name begins the printed file's name
//! (Orca names output `<model>_<filament>_<time>.gcode`) in the configured model folders.

use crate::config::{Config, home};
use crate::printer;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A model's triangles, centred on X and Y, resting on Z = 0, in mm.
struct Mesh {
    tris: Vec<[f32; 9]>,
    size: [f32; 3],
}

fn read_stl(path: &Path) -> Result<Vec<[f32; 9]>> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() >= 84 {
        let n = u32::from_le_bytes(bytes[80..84].try_into().unwrap()) as usize;
        if bytes.len() == 84 + n * 50 {
            let mut tris = Vec::with_capacity(n);
            for i in 0..n {
                let base = 84 + i * 50 + 12;
                let mut t = [0f32; 9];
                for (k, v) in t.iter_mut().enumerate() {
                    let o = base + k * 4;
                    *v = f32::from_le_bytes(bytes[o..o + 4].try_into().unwrap());
                }
                tris.push(t);
            }
            return Ok(tris);
        }
    }
    // ASCII STL: every "vertex x y z", three to a triangle.
    let text = String::from_utf8_lossy(&bytes);
    let mut verts = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("vertex") {
            let v: Vec<f32> = rest.split_whitespace().filter_map(|s| s.parse().ok()).collect();
            if v.len() == 3 {
                verts.extend(v);
            }
        }
    }
    if verts.len() < 9 {
        bail!("{} is no STL with triangles", path.display());
    }
    Ok(verts.chunks_exact(9).map(|c| c.try_into().unwrap()).collect())
}

fn load_mesh(path: &Path) -> Result<Mesh> {
    let mut tris = read_stl(path)?;
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for t in &tris {
        for v in t.chunks_exact(3) {
            for a in 0..3 {
                lo[a] = lo[a].min(v[a]);
                hi[a] = hi[a].max(v[a]);
            }
        }
    }
    let shift = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0, lo[2]];
    for t in &mut tris {
        for (k, v) in t.iter_mut().enumerate() {
            *v -= shift[k % 3];
        }
    }
    Ok(Mesh { tris, size: [hi[0] - lo[0], hi[1] - lo[1], hi[2] - lo[2]] })
}

fn stem_lower(p: &Path) -> String {
    p.file_stem().unwrap_or_default().to_string_lossy().to_lowercase()
}

/// The model file for a printed file name, if one can be found.
fn find_model(cfg: &Config, printed: &str) -> Option<PathBuf> {
    let name = printed.rsplit('/').next().unwrap_or(printed);
    // A job spool sliced and sent: its folder holds the same file name and a job.json naming the model.
    if let Ok(jobs) = std::fs::read_dir(cfg.jobs_dir()) {
        for job in jobs.flatten() {
            let dir = job.path();
            if dir.join(name).is_file() {
                let model = std::fs::read_to_string(dir.join("job.json")).ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v.get("model").and_then(Value::as_str).map(PathBuf::from));
                if let Some(m) = model.filter(|m| m.is_file()) {
                    return Some(m);
                }
            }
        }
    }
    // The longest model name that the printed name starts with, before a '_' or the end.
    let printed_stem = stem_lower(Path::new(name));
    let mut best: Option<(usize, PathBuf)> = None;
    for dir in &cfg.model_dirs {
        let dir = match dir.strip_prefix("~/") {
            Some(rest) => home().join(rest),
            None => PathBuf::from(dir),
        };
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("stl")) {
                continue;
            }
            let stem = stem_lower(&p);
            let fits = printed_stem == stem
                || printed_stem.strip_prefix(&stem).is_some_and(|rest| rest.starts_with('_'));
            if fits && best.as_ref().is_none_or(|(len, _)| stem.len() > *len) {
                best = Some((stem.len(), p));
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Writes the mesh as JSON for the view, once per model version, and returns its path.
fn cached_mesh(model: &Path) -> Result<(PathBuf, [f32; 3])> {
    let meta = std::fs::metadata(model)?;
    let mtime = meta.modified()?.duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in format!("{}:{mtime}:{}", model.display(), meta.len()).bytes() {
        hash = (hash ^ b as u64).wrapping_mul(0x100000001b3);
    }
    let dir = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".cache"))
        .join("spool/view");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{hash:016x}.json"));
    let mesh = load_mesh(model)?;
    if !path.is_file() {
        let flat: Vec<Value> = mesh.tris.iter().flatten().map(|v| json!((v * 100.0).round() / 100.0)).collect();
        let out = json!({"model": model, "size": mesh.size, "triangles": flat});
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, out.to_string())?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok((path, mesh.size))
}

pub fn view(cfg: &Config) -> Result<Value> {
    let raw = printer::raw_status(&crate::discover::host(cfg)?, Duration::from_secs(3))?;
    let mut out = printer::summarize(&raw);
    let file = raw.get("printFileName").and_then(Value::as_str).unwrap_or("");
    let has_job = out.get("job").is_some() && !file.is_empty();
    out["model"] = Value::Null;
    if has_job {
        if let Some(model) = find_model(cfg, file) {
            match cached_mesh(&model) {
                Ok((mesh, size)) => out["model"] = json!({"path": model, "mesh": mesh, "size_mm": size}),
                Err(e) => out["model_error"] = json!(format!("{e:#}")),
            }
        }
    }
    Ok(out)
}
