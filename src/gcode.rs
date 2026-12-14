//! Reads what a sliced G-code file says about itself: Orca writes its estimates and every setting as comments.

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Settings worth checking before a print, as Orca names them.
const KEY_SETTINGS: &[&str] = &[
    "printer_settings_id",
    "print_settings_id",
    "filament_settings_id",
    "printer_model",
    "filament_type",
    "layer_height",
    "initial_layer_print_height",
    "wall_loops",
    "top_shell_layers",
    "bottom_shell_layers",
    "sparse_infill_density",
    "sparse_infill_pattern",
    "enable_support",
    "brim_type",
    "nozzle_temperature",
    "nozzle_temperature_initial_layer",
    "curr_bed_type",
    "hot_plate_temp",
    "textured_plate_temp",
    "outer_wall_speed",
    "inner_wall_speed",
    "sparse_infill_speed",
    "slow_down_layer_time",
    "filament_max_volumetric_speed",
];

#[derive(Serialize, Debug)]
pub struct Summary {
    pub path: PathBuf,
    pub estimated_time: Option<String>,
    pub estimated_seconds: Option<u64>,
    pub layers: Option<u64>,
    pub height_mm: Option<f64>,
    pub filament_g: Option<f64>,
    pub filament_m: Option<f64>,
    pub settings: BTreeMap<String, String>,
}

/// "1d 2h 3m 4s" to seconds.
pub fn parse_duration(s: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut any = false;
    for part in s.split_whitespace() {
        let (num, unit) = part.split_at(part.len().checked_sub(1)?);
        let n: u64 = num.parse().ok()?;
        total += n * match unit {
            "d" => 86400,
            "h" => 3600,
            "m" => 60,
            "s" => 1,
            _ => return None,
        };
        any = true;
    }
    any.then_some(total)
}

pub fn inspect(path: &Path) -> Result<Summary> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut comments: BTreeMap<&str, &str> = BTreeMap::new();
    let mut max_z: Option<f64> = None;
    for line in text.lines() {
        if let Some(z) = line.strip_prefix(";Z:") {
            if let Ok(z) = z.trim().parse::<f64>() {
                max_z = Some(max_z.map_or(z, |m: f64| m.max(z)));
            }
        } else if let Some(rest) = line.strip_prefix("; ") {
            if let Some((k, v)) = rest.split_once(" = ") {
                comments.entry(k.trim()).or_insert(v.trim());
            }
        }
    }
    let num = |k: &str| comments.get(k).and_then(|v| v.split(',').next()).and_then(|v| v.trim().parse::<f64>().ok());
    let estimated_time = comments.get("estimated printing time (normal mode)").map(|s| s.to_string());
    let settings = KEY_SETTINGS
        .iter()
        .filter_map(|k| comments.get(k).map(|v| (k.to_string(), v.trim_matches('"').to_string())))
        .collect();
    Ok(Summary {
        path: path.to_path_buf(),
        estimated_seconds: estimated_time.as_deref().and_then(parse_duration),
        estimated_time,
        layers: num("total layers count").map(|n| n as u64),
        height_mm: max_z,
        filament_g: num("total filament used [g]").or_else(|| num("filament used [g]")),
        filament_m: num("filament used [mm]").map(|mm| (mm / 10.0).round() / 100.0),
        settings,
    })
}

#[cfg(test)]
mod tests {
    use super::parse_duration;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("49m 40s"), Some(2980));
        assert_eq!(parse_duration("1d 2h 0m 5s"), Some(93605));
        assert_eq!(parse_duration("soon"), None);
    }
}
