//! The printer's camera. K1-family firmware streams H.264 over WebRTC and takes the offer on port 8000:
//! POST /call/webrtc_local with the offer as base64 JSON, and the answer comes back the same way.
//!
//! str0m does the WebRTC part and a ffmpeg child process turns the H.264 into JPEG frames.

use crate::config::{Config, home};
use crate::discover;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, KeyframeRequestKind, MediaKind};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

const PORT: u16 = 8000;
/// How long to wait for a picture, at the start and between two frames.
const STALL: Duration = Duration::from_secs(12);
/// Frame files a stream cycles through, so a reader can finish one while the next is written.
const RING: usize = 4;

/// The one format offered: H.264 constrained baseline 3.1 in fragments, which is what the camera sends.
const PAYLOAD: u8 = 108;
const PROFILE: u32 = 0x42e01f;

/// Makes the firmware's answer valid. It always calls the media "0" whatever the offer called it, puts the
/// c= line among the attributes, adds a second H.264 format that was not offered, and repeats the
/// offered one's fmtp with x-google parameters that would overwrite the real ones.
fn clean_answer(sdp: &str, mid: &str) -> String {
    let ours = PAYLOAD.to_string();
    let mut lines: Vec<String> = Vec::new();
    let mut connection = None;
    let mut media_at = 0;
    for line in sdp.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
        let about = ["a=rtpmap:", "a=fmtp:", "a=rtcp-fb:"].iter()
            .find_map(|p| line.strip_prefix(p)).and_then(|r| r.split_whitespace().next());
        if about.is_some_and(|pt| pt != ours) || line.contains("x-google-") {
            continue;
        }
        if line.starts_with("m=video ") {
            let head: Vec<&str> = line.split_whitespace().take(3).collect();
            lines.push(format!("{} {ours}", head.join(" ")));
            media_at = lines.len();
        } else if line.starts_with("c=") {
            connection = Some(line.to_string());
        } else if line.starts_with("a=group:BUNDLE") {
            lines.push(format!("a=group:BUNDLE {mid}"));
        } else if line.starts_with("a=mid:") {
            lines.push(format!("a=mid:{mid}"));
        } else {
            lines.push(line.to_string());
        }
    }
    if let Some(c) = connection {
        lines.insert(media_at, c);
    }
    lines.join("\r\n") + "\r\n"
}

fn exchange(host: &str, offer: &SdpOffer, mid: &str) -> Result<SdpAnswer> {
    let body = BASE64.encode(json!({"type": "offer", "sdp": offer.to_sdp_string()}).to_string());
    let reply = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .post(&format!("http://{host}:{PORT}/call/webrtc_local"))
        .set("Content-Type", "plain/text")
        .send_string(&body)
        .with_context(|| format!("the camera at {host}:{PORT} did not answer"))?
        .into_string()?;
    let bytes = BASE64.decode(reply.trim()).context("the camera's answer is not base64")?;
    let answer: Value = serde_json::from_slice(&bytes).context("the camera's answer is not JSON")?;
    let sdp = answer.get("sdp").and_then(Value::as_str).ok_or_else(|| anyhow!("the camera sent no answer: {answer}"))?;
    SdpAnswer::from_sdp_string(&clean_answer(sdp, mid)).map_err(|e| anyhow!("reading the camera's answer: {e}"))
}

fn connect(host: &str) -> Result<(Rtc, UdpSocket)> {
    // Connecting a UDP socket sends nothing, but tells which of our addresses faces the printer.
    let probe = UdpSocket::bind("0.0.0.0:0")?;
    probe.connect((host, PORT)).with_context(|| format!("no route to {host}"))?;
    let socket = UdpSocket::bind((probe.local_addr()?.ip(), 0))?;

    str0m::crypto::from_feature_flags().install_process_default();
    let mut config = RtcConfig::new().clear_codecs();
    config.codec_config().add_h264(PAYLOAD.into(), None, true, PROFILE);
    let mut rtc = config.build(Instant::now());
    rtc.add_local_candidate(Candidate::host(socket.local_addr()?, "udp")?);
    let mut api = rtc.sdp_api();
    let mid = api.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, pending): (SdpOffer, SdpPendingOffer) = api.apply().ok_or_else(|| anyhow!("no offer to send"))?;
    let answer = exchange(host, &offer, &mid)?;
    rtc.sdp_api().accept_answer(pending, answer).map_err(|e| anyhow!("the camera's answer was not usable: {e}"))?;
    Ok((rtc, socket))
}

/// Cuts a run of JPEG files into single ones. 0xFFD9 ends a JPEG: image data never contains it.
#[derive(Default)]
struct JpegSplitter {
    buf: Vec<u8>,
    scanned: usize,
}

impl JpegSplitter {
    fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(at) = self.buf[self.scanned..].windows(2).position(|w| w == [0xFF, 0xD9]) {
            let rest = self.buf.split_off(self.scanned + at + 2);
            out.push(std::mem::replace(&mut self.buf, rest));
            self.scanned = 0;
        }
        self.scanned = self.buf.len().saturating_sub(1);
        out
    }
}

/// Width and height from a JPEG's frame header.
fn jpeg_size(jpeg: &[u8]) -> Option<(u16, u16)> {
    let mut i = 2;
    while i + 9 <= jpeg.len() && jpeg[i] == 0xFF {
        let be = |o: usize| u16::from_be_bytes([jpeg[o], jpeg[o + 1]]);
        if matches!(jpeg[i + 1], 0xC0..=0xC2) {
            return Some((be(i + 7), be(i + 5)));
        }
        i += 2 + be(i + 2) as usize;
    }
    None
}

/// ffmpeg, killed when dropped.
struct Decoder {
    child: Child,
    frames: Receiver<Vec<u8>>,
}

impl Decoder {
    fn start() -> Result<Self> {
        let mut child = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-fflags", "nobuffer", "-flags", "low_delay"])
            // One thread: ffmpeg otherwise holds back a frame per thread.
            .args(["-threads", "1", "-probesize", "32", "-analyzeduration", "0", "-f", "h264", "-i", "pipe:0"])
            // Raw H.264 has no timestamps, and the encoder refuses two equal ones: count frames instead.
            .args(["-vf", "setpts=N/(25*TB)", "-fps_mode", "passthrough", "-c:v", "mjpeg", "-q:v", "4", "-flush_packets", "1"])
            .args(["-f", "image2pipe", "pipe:1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting ffmpeg, which the camera needs")?;
        let mut stdout = child.stdout.take().unwrap();
        let (tx, frames) = channel();
        std::thread::spawn(move || {
            let mut splitter = JpegSplitter::default();
            let mut buf = vec![0u8; 64 * 1024];
            while let Ok(n @ 1..) = stdout.read(&mut buf) {
                for jpeg in splitter.push(&buf[..n]) {
                    if tx.send(jpeg).is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Decoder { child, frames })
    }

    fn write(&mut self, h264: &[u8]) -> Result<()> {
        self.child.stdin.as_mut().unwrap().write_all(h264).context("ffmpeg stopped")
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Receives the camera's picture and hands each JPEG to `on_frame` until that returns false.
fn receive(host: &str, mut on_frame: impl FnMut(Vec<u8>) -> Result<bool>) -> Result<()> {
    let (mut rtc, socket) = connect(host)?;
    let mut decoder = Decoder::start()?;
    let mut buf = vec![0u8; 2048];
    let mut last_frame = Instant::now();
    let mut connected = false;
    loop {
        loop {
            match decoder.frames.try_recv() {
                Ok(jpeg) => {
                    last_frame = Instant::now();
                    if !on_frame(jpeg)? {
                        rtc.disconnect();
                        return Ok(());
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => bail!("ffmpeg stopped"),
            }
        }
        if last_frame.elapsed() > STALL {
            bail!("no picture from the camera for {} s ({})", STALL.as_secs(),
                if connected { "connected, but no video came" } else { "the connection was not made" });
        }
        let until = match rtc.poll_output()? {
            Output::Transmit(t) => {
                socket.send_to(&t.contents, t.destination)?;
                continue;
            }
            Output::Event(event) => {
                match event {
                    Event::Connected => connected = true,
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => bail!("the camera hung up"),
                    Event::MediaData(data) => {
                        if !data.contiguous {
                            if let Some(mut w) = rtc.writer(data.mid) {
                                let _ = w.request_keyframe(data.rid, KeyframeRequestKind::Pli);
                            }
                        }
                        decoder.write(&data.data)?;
                    }
                    _ => {}
                }
                continue;
            }
            Output::Timeout(t) => t,
        };
        // Wake at least every 20 ms, to pass on decoded frames.
        let wait = until.saturating_duration_since(Instant::now()).min(Duration::from_millis(20));
        if !wait.is_zero() {
            socket.set_read_timeout(Some(wait))?;
            match socket.recv_from(&mut buf) {
                Ok((n, source)) => {
                    // Anything that is not WebRTC traffic is dropped.
                    if let Ok(contents) = buf[..n].try_into() {
                        let destination = socket.local_addr()?;
                        rtc.handle_input(Input::Receive(
                            Instant::now(),
                            Receive { proto: Protocol::Udp, source, destination, contents },
                        ))?;
                    }
                    continue;
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => return Err(e.into()),
            }
        }
        rtc.handle_input(Input::Timeout(Instant::now()))?;
    }
}

/// One picture, as JPEG bytes.
pub fn jpeg(cfg: &Config) -> Result<Vec<u8>> {
    let mut shot = None;
    receive(&discover::host(cfg)?, |jpeg| {
        shot = Some(jpeg);
        Ok(false)
    })?;
    shot.ok_or_else(|| anyhow!("the camera sent no picture"))
}

fn write_whole(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// Saves one picture and says where.
pub fn snapshot(cfg: &Config, out: Option<&Path>) -> Result<Value> {
    let path = match out {
        Some(p) => std::path::absolute(p)?,
        None => {
            let dir = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|p| p.is_absolute())
                .unwrap_or_else(|| home().join(".cache")).join("spool");
            std::fs::create_dir_all(&dir)?;
            dir.join("camera.jpg")
        }
    };
    let jpeg = jpeg(cfg)?;
    write_whole(&path, &jpeg)?;
    let (width, height) = jpeg_size(&jpeg).unwrap_or_default();
    Ok(json!({"image": path, "width": width, "height": height}))
}

/// Where streams keep their frames: memory-backed when the session has a runtime folder.
fn stream_root() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".cache")).join("spool-camera")
}

/// Removes the frames of streams that were killed: folders named after a process that is gone.
fn sweep(root: &Path) {
    for e in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.parse::<u32>().is_ok() && !Path::new("/proc").join(&name).exists() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Streams until the reader goes away: prints the path of each new frame, one a line.
pub fn stream(cfg: &Config, fps: f64) -> Result<()> {
    if !(0.1..=30.0).contains(&fps) {
        bail!("--fps must be between 0.1 and 30");
    }
    let root = stream_root();
    sweep(&root);
    let dir = root.join(std::process::id().to_string());
    std::fs::create_dir_all(&dir)?;
    let gap = Duration::from_secs_f64(1.0 / fps);
    let mut due = Instant::now();
    let mut n = 0;
    let mut out = std::io::stdout().lock();
    let result = receive(&discover::host(cfg)?, |jpeg| {
        let now = Instant::now();
        if now < due {
            return Ok(true);
        }
        // Keep the average rate, but never catch up with a burst.
        due = (due + gap).max(now);
        let path = dir.join(format!("{}.jpg", n % RING));
        n += 1;
        write_whole(&path, &jpeg)?;
        Ok(writeln!(out, "{}", path.display()).and_then(|_| out.flush()).is_ok())
    });
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// One picture as base64, for an MCP image.
pub fn base64_jpeg(cfg: &Config) -> Result<String> {
    Ok(BASE64.encode(jpeg(cfg)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_jpegs_across_reads() {
        let mut s = JpegSplitter::default();
        assert!(s.push(&[0xFF, 0xD8, 1, 2, 0xFF]).is_empty());
        let got = s.push(&[0xD9, 0xFF, 0xD8, 3, 0xFF, 0xD9, 0xFF]);
        assert_eq!(got, vec![vec![0xFF, 0xD8, 1, 2, 0xFF, 0xD9], vec![0xFF, 0xD8, 3, 0xFF, 0xD9]]);
        assert_eq!(s.push(&[0xD8, 0xFF, 0xD9]), vec![vec![0xFF, 0xD8, 0xFF, 0xD9]]);
    }

    #[test]
    fn reads_jpeg_size() {
        // An APP0 of 4 bytes, then a frame header for 1280x720.
        let j = [0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0, 0xFF, 0xC0, 0, 17, 8, 2, 0xD0, 5, 0, 3, 0];
        assert_eq!(jpeg_size(&j), Some((1280, 720)));
        assert_eq!(jpeg_size(&[0xFF, 0xD8]), None);
    }

    #[test]
    fn repairs_the_answer() {
        // As a K1C sends it, shortened.
        let sdp = "v=0\r\na=group:BUNDLE 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96 108\r\na=rtcp-fb:108 nack\r\n\
            a=fmtp:96 profile-level-id=42e01f\r\na=fmtp:108 packetization-mode=1\r\n\
            a=fmtp:108 x-google-max-bitrate=6000\r\na=rtpmap:96 H264/90000\r\na=rtpmap:108 H264/90000\r\n\
            c=IN IP4 0.0.0.0\r\na=mid:0\r\n\r\n";
        assert_eq!(clean_answer(sdp, "Xy"), "v=0\r\na=group:BUNDLE Xy\r\nm=video 9 UDP/TLS/RTP/SAVPF 108\r\n\
            c=IN IP4 0.0.0.0\r\na=rtcp-fb:108 nack\r\na=fmtp:108 packetization-mode=1\r\n\
            a=rtpmap:108 H264/90000\r\na=mid:Xy\r\n");
    }
}
