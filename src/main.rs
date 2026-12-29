mod camera;
mod config;
mod discover;
mod gcode;
mod mcp;
mod ops;
mod printer;
mod profiles;
mod slicer;
mod view;

use anyhow::{Result, anyhow};
use clap::{Parser, Subcommand};
use config::Config;
use serde_json::Value;
use std::path::PathBuf;

/// Agent-first slicing and printing for Creality printers, using OrcaSlicer's engine.
/// Every command prints JSON.
#[derive(Parser)]
#[command(name = "spool", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the settings, or set one: `spool config printer_host 192.168.1.50`
    Config { key: Option<String>, value: Option<String> },
    /// Printer, process and filament profiles
    #[command(subcommand)]
    Profiles(ProfilesCmd),
    /// Slice a model (STL, 3MF, OBJ, STEP) into G-code
    Slice {
        model: PathBuf,
        #[arg(long)]
        machine: Option<String>,
        #[arg(long)]
        process: Option<String>,
        #[arg(long)]
        filament: Option<String>,
        /// Override a setting by its Orca name, e.g. --set sparse_infill_density=100 --set wall_loops=6
        #[arg(long = "set", value_name = "KEY=VALUE")]
        set: Vec<String>,
    },
    /// Summarize a sliced G-code file
    Inspect { gcode: PathBuf },
    /// The printer
    #[command(subcommand)]
    Printer(PrinterCmd),
    /// Run as an MCP server on stdin/stdout
    Mcp,
}

#[derive(Subcommand)]
enum ProfilesCmd {
    /// Fetch the profiles of the configured Orca version
    Sync,
    /// List profiles of a type: machine, process or filament
    List {
        kind: String,
        filter: Option<String>,
        /// Include profiles meant for other printers
        #[arg(long)]
        all: bool,
    },
    /// Show a profile's complete settings
    Show {
        name: String,
        #[arg(long)]
        grep: Option<String>,
    },
}

#[derive(Subcommand)]
enum PrinterCmd {
    /// Model and firmware
    Info,
    /// Temperatures, progress and state
    Status {
        /// Everything the printer reports, unfiltered
        #[arg(long)]
        raw: bool,
    },
    /// G-code files on the printer
    Files,
    /// Search the local network for the printer and save its new address
    Find,
    /// Status plus the model being printed, as a mesh file for a live 3D view
    View,
    /// A picture from the printer's camera, saved as JPEG
    Camera {
        /// Where to save it; normally ~/.cache/spool/camera.jpg
        #[arg(long, conflicts_with = "stream")]
        out: Option<PathBuf>,
        /// Keep going: print the path of each new frame, one a line, instead of JSON
        #[arg(long)]
        stream: bool,
        /// Most frames a second for --stream
        #[arg(long, default_value_t = 10.0, requires = "stream")]
        fps: f64,
    },
    /// Upload a G-code file, and start it with --start
    Send {
        gcode: PathBuf,
        #[arg(long)]
        start: bool,
    },
}

fn parse_sets(sets: &[String]) -> Result<Vec<(String, String)>> {
    sets.iter()
        .map(|s| {
            s.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                .ok_or_else(|| anyhow!("--set takes KEY=VALUE, got '{s}'"))
        })
        .collect()
}

fn run(cli: Cli) -> Result<Value> {
    let mut cfg = Config::load()?;
    match cli.cmd {
        Cmd::Config { key, value } => {
            if let (Some(k), Some(v)) = (&key, &value) {
                cfg.set(k, v)?;
                cfg.save()?;
            }
            let all = serde_json::to_value(&cfg)?;
            Ok(match (key, value) {
                (Some(k), None) => all.get(&k).cloned().ok_or_else(|| anyhow!("unknown setting '{k}'"))?,
                _ => all,
            })
        }
        Cmd::Profiles(ProfilesCmd::Sync) => ops::profiles_sync(&cfg),
        Cmd::Profiles(ProfilesCmd::List { kind, filter, all }) => ops::profiles_list(&cfg, &kind, filter.as_deref(), all),
        Cmd::Profiles(ProfilesCmd::Show { name, grep }) => ops::profiles_show(&cfg, &name, grep.as_deref()),
        Cmd::Slice { model, machine, process, filament, set } => ops::slice(
            &cfg,
            &slicer::Request { model, machine, process, filament, overrides: parse_sets(&set)? },
        ),
        Cmd::Inspect { gcode } => ops::inspect(&gcode),
        Cmd::Printer(PrinterCmd::Info) => ops::printer_info(&cfg),
        Cmd::Printer(PrinterCmd::Status { raw }) => ops::printer_status(&cfg, raw),
        Cmd::Printer(PrinterCmd::Files) => ops::printer_files(&cfg),
        Cmd::Printer(PrinterCmd::Find) => discover::find_and_save(&mut cfg),
        Cmd::Printer(PrinterCmd::View) => view::view(&cfg),
        Cmd::Printer(PrinterCmd::Camera { stream: true, fps, .. }) => {
            camera::stream(&cfg, fps)?;
            Ok(Value::Null)
        }
        Cmd::Printer(PrinterCmd::Camera { out, .. }) => camera::snapshot(&cfg, out.as_deref()),
        Cmd::Printer(PrinterCmd::Send { gcode, start }) => ops::printer_send(&cfg, &gcode, start),
        Cmd::Mcp => {
            mcp::serve()?;
            Ok(Value::Null)
        }
    }
}

fn main() {
    let cli = Cli::parse();
    let quiet = matches!(cli.cmd, Cmd::Mcp | Cmd::Printer(PrinterCmd::Camera { stream: true, .. }));
    match run(cli) {
        Ok(v) if !quiet => println!("{}", serde_json::to_string_pretty(&v).unwrap()),
        Ok(_) => {}
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    }
}
