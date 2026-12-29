# spool

Agent-first slicing and printing for Creality printers. A small Rust program with no GUI: an AI agent
(or you) drives it through an MCP server or a JSON-printing command line.

It does not reimplement slicing. It feeds OrcaSlicer's engine through Orca's command line, and does
everything around it itself:

- **Profiles**: reads Orca's printer, process and filament profiles as JSON from the OrcaSlicer
  repository, at the installed version, and resolves their `inherits` chains. Orca's own `.opc`
  preset store is binary and undocumented, so spool doesn't use it.
- **Overrides**: any Orca setting by name, e.g. `sparse_infill_density=100`. Arrays and `%` signs
  are kept in the shape Orca expects. An unknown name is refused with similar names.
- **G-code inspection**: time, layers, height, filament and the settings actually used, read from
  the G-code itself, so an agent can check that what was sliced is what was asked for.
- **Printer**: talks to stock Creality firmware (tested on a K1C) the way Orca's CrealityPrint host
  does. It reads `GET /info` and `POST /upload/<name>` on port 80. Status, file list and
  `opGcodeFile: printprt:<path>` go over the JSON websocket on port 9999. No root is needed.

## Setup

```sh
cargo build --release && install -m755 target/release/spool ~/.local/bin/
spool printer find                        # or: spool config printer_host 192.168.1.50
spool config orca ~/Applications/OrcaSlicer/AppRun
spool config orca_version 2.5.3            # equal to the installed Orca
spool profiles sync                        # fetches profile JSON into ~/.local/share/spool
claude mcp add spool --scope user -- ~/.local/bin/spool mcp
```

The settings are in `~/.config/spool/config.json`, and sliced jobs go to `~/.local/share/spool/jobs/`.

## Command line

```sh
spool profiles list filament petg
spool profiles show "0.20mm Standard @Creality K1C" --grep infill
spool slice part.stl --filament "CR-PETG @K1C-all" --set sparse_infill_density=100 --set wall_loops=6
spool inspect job.gcode
spool printer status
spool printer files
spool printer find                      # search the network for the printer, save its address
spool printer view                      # status + the printed model as a mesh, for live 3D views
spool printer camera                    # a picture from the camera, saved as JPEG
spool printer camera --stream --fps 10  # prints the path of each new frame, one a line
spool printer send job.gcode            # upload only
spool printer send job.gcode --start    # upload and start; refused while the printer is busy
```

## MCP tools

| Tool | Does |
|---|---|
| `list_profiles` | Profile names for the configured printer |
| `show_profile` | A profile's resolved settings, filterable |
| `slice` | Model to G-code, with optional profiles and overrides |
| `inspect_gcode` | Summary of any G-code file |
| `printer_status` | State, temperatures, job progress |
| `printer_files` | Files on the printer |
| `printer_camera` | A picture from the printer's camera |
| `send_to_printer` | Upload, and start only when `start: true` |
| `find_printer` | Search the network for the printer and save its address |

`send_to_printer` tells the agent to start a print only after the user has confirmed it. spool itself
refuses to start unless the printer reports idle (0), finished (2) or stopped (4). Of these codes, only
1 = printing has been seen on a real printer. The others follow Creality's apps, and any unknown state
counts as busy.

## When the printer's address changes

Printers usually get their address by DHCP, so it can change. Every printer command first checks that
`printer_host` answers. If it does not, spool scans the local IPv4 subnets (/22 to /30) for port 9999
and asks each answer for `/info`. A /24 takes about two seconds.
Once the printer has answered, its MAC (`printer_mac`) is saved, and a search accepts only that printer.
The new address is written to the config. A search that finds nothing is not repeated for a minute,
so a printer that is off does not make every status poll scan the network.

## Live 3D view

`spool printer view` finds the model being printed by name. It first looks for a job spool sliced
(`job.json`), then for an STL whose name begins the printed file's name in `model_dirs`. It writes the
mesh as JSON to `~/.cache/spool/view/`. The Omarchy bar plugin `ronnie.print-view`
(`~/.config/omarchy/plugins/ronnie.print-view`) uses it to show the model in 3D, solid up to the current layer.

## Camera

Stock K1 firmware streams its camera as H.264 over WebRTC, set up through `POST /call/webrtc_local` on
port 8000. spool receives it itself and decodes it with `ffmpeg`, which must be installed. `--stream`
keeps the last four frames in `$XDG_RUNTIME_DIR/spool-camera/<pid>/` and stops when its reader goes away.
Building needs OpenSSL's headers.

## Limits

- Models are sliced as oriented in the file and centred on the plate. There is no auto-orient.
- One plate and one filament. CFS multi-colour is not supported.
- Pause and stop are not implemented yet.

## License

MIT or Apache-2.0, at your option. spool contains no OrcaSlicer code: it runs Orca's command line and
downloads its profiles (AGPL-3.0) at run time, so they are not part of this repository.
