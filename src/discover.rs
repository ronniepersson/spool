//! Finds the printer again when its address changes (DHCP), by scanning the local IPv4 subnets for the websocket port and asking each answer for /info. A printer whose MAC
//! address is known is only accepted if the MAC matches.

use crate::config::{Config, data_dir};
use crate::printer;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::process::Command;
use std::time::{Duration, SystemTime};

const WS_PORT: u16 = 9999;
/// After a scan that found nothing, scans are skipped for this long, so a printer that is off does not
/// make every status poll scan the network.
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Whether something answers on the printer's websocket port at `host`.
pub fn reachable(host: &str, timeout: Duration) -> bool {
    let Ok(addrs) = (host, WS_PORT).to_socket_addrs() else { return false };
    addrs.into_iter().any(|a| TcpStream::connect_timeout(&a, timeout).is_ok())
}

fn norm_mac(m: &str) -> String {
    m.chars().filter(char::is_ascii_hexdigit).collect::<String>().to_uppercase()
}

/// The /info of a printer at `host`, if it is one: a JSON object with a model.
fn probe(host: &str) -> Option<Value> {
    let info = printer::info_quick(host).ok()?;
    info.get("model")?;
    Some(info)
}

/// Local IPv4 networks worth scanning: global addresses with a prefix of /22 to /30.
fn subnets() -> Vec<(Ipv4Addr, u8)> {
    let Ok(out) = Command::new("ip").args(["-4", "-o", "addr", "show", "scope", "global"]).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            it.position(|w| w == "inet")?;
            let (ip, prefix) = it.next()?.split_once('/')?;
            Some((ip.parse().ok()?, prefix.parse().ok()?))
        })
        .filter(|&(_, p)| (22..=30).contains(&p))
        .collect()
}

fn hosts_of(ip: Ipv4Addr, prefix: u8) -> Vec<Ipv4Addr> {
    let mask = u32::MAX << (32 - prefix);
    let net = u32::from(ip) & mask;
    (1..(!mask)).map(|i| Ipv4Addr::from(net | i)).filter(|&h| h != ip).collect()
}

/// Addresses in the local subnets with the websocket port open.
fn scan() -> Vec<Ipv4Addr> {
    let hosts: Vec<Ipv4Addr> = subnets().into_iter().flat_map(|(ip, p)| hosts_of(ip, p)).collect();
    let mut open = Vec::new();
    for chunk in hosts.chunks(256) {
        let handles: Vec<_> = chunk
            .iter()
            .map(|&h| {
                std::thread::spawn(move || {
                    let addr = SocketAddr::from((h, WS_PORT));
                    TcpStream::connect_timeout(&addr, Duration::from_millis(600)).is_ok().then_some(h)
                })
            })
            .collect();
        open.extend(handles.into_iter().filter_map(|t| t.join().ok().flatten()));
    }
    open
}

fn stamp() -> std::path::PathBuf {
    data_dir().join("discover-failed")
}

fn recently_failed() -> bool {
    std::fs::metadata(stamp())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < RETRY_AFTER)
}

/// Looks for the printer and returns its address and /info. Every printer found, matching or not, is
/// listed in the error when none fits.
pub fn find(cfg: &Config) -> Result<(String, Value)> {
    let want = norm_mac(&cfg.printer_mac);
    let fits = |info: &Value| {
        want.is_empty() || info.get("mac").and_then(Value::as_str).is_some_and(|m| norm_mac(m) == want)
    };
    let mut seen = Vec::new();
    let mut matches = Vec::new();
    for ip in scan() {
        let ip = ip.to_string();
        if let Some(info) = probe(&ip) {
            seen.push(json!({"host": ip, "info": info}));
            if fits(&info) {
                matches.push((ip, info));
            }
        }
    }
    match matches.len() {
        1 => Ok(matches.pop().unwrap()),
        0 if seen.is_empty() => bail!("no printer found on the local network (is it on?)"),
        0 => bail!("no printer with MAC {want} found; printers seen: {}", Value::Array(seen)),
        _ => bail!(
            "several printers found, pick one with `spool config printer_host <ip>`: {}",
            Value::Array(seen)
        ),
    }
}

/// Records a printer's identity, so a later search accepts only this printer.
fn remember(cfg: &mut Config, host: &str, info: &Value) {
    cfg.printer_host = host.to_string();
    if let Some(mac) = info.get("mac").and_then(Value::as_str) {
        cfg.printer_mac = norm_mac(mac);
    }
}

/// The printer's address: the configured one while it answers, otherwise a newly found one, which is
/// saved to the config. Learns the printer's MAC the first time it answers, so the search can tell it
/// apart from other printers.
pub fn host(cfg: &Config) -> Result<String> {
    let configured = cfg.printer_host.trim();
    if !configured.is_empty() && reachable(configured, Duration::from_millis(1500)) {
        if cfg.printer_mac.is_empty() {
            if let Some(info) = probe(configured) {
                let mut new = cfg.clone();
                remember(&mut new, configured, &info);
                let _ = new.save();
            }
        }
        return Ok(configured.to_string());
    }
    if recently_failed() {
        if configured.is_empty() {
            bail!("no printer set and none found lately: run `spool printer find` or `spool config printer_host <ip>`");
        }
        bail!("printer at {configured} does not answer, and a search found it nowhere else in the last minute");
    }
    match find(cfg) {
        Ok((ip, info)) => {
            let _ = std::fs::remove_file(stamp());
            let mut new = cfg.clone();
            remember(&mut new, &ip, &info);
            new.save()?;
            Ok(ip)
        }
        Err(e) => {
            let _ = std::fs::create_dir_all(data_dir());
            let _ = std::fs::write(stamp(), "");
            if configured.is_empty() {
                Err(e)
            } else {
                Err(e.context(format!("printer at {configured} does not answer")))
            }
        }
    }
}

/// `spool printer find`: searches regardless of the configured address and saves what it finds.
pub fn find_and_save(cfg: &mut Config) -> Result<Value> {
    let old = cfg.printer_host.clone();
    let (ip, info) = find(cfg)?;
    let _ = std::fs::remove_file(stamp());
    remember(cfg, &ip, &info);
    cfg.save()?;
    Ok(json!({"printer_host": ip, "previous_host": old, "printer_mac": cfg.printer_mac, "info": info}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_hosts() {
        let h = hosts_of("192.168.86.32".parse().unwrap(), 24);
        assert_eq!(h.len(), 253);
        assert_eq!(h[0], Ipv4Addr::new(192, 168, 86, 1));
        assert_eq!(*h.last().unwrap(), Ipv4Addr::new(192, 168, 86, 254));
    }

    #[test]
    fn macs_compare_without_separators() {
        assert_eq!(norm_mac("fc:ee:28:0b:39:63"), "FCEE280B3963");
    }
}
