//! Headless Chromium CDP HTML-to-tiles renderer and local asset reference extractor
//! for OmaRex's docked viewer pane.
//!
//! Renders `.html` / `.htm` files via an installed Chromium-family browser (`chromium`,
//! `google-chrome-stable`, `google-chrome`, `brave`, `chromium-browser`, or
//! `OMAREX_HTML_BROWSER`) using Chrome DevTools Protocol over a loopback WebSocket,
//! slicing tall pages into crisp HiDPI RGBA8 vertical tiles that fit well inside GPU
//! texture limits without pagination breaks.

use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use image::ImageFormat;
use serde_json::{Value, json};

use crate::media_viewer::{RgbaFrame, dynamic_image_to_rgba_frame};

/// Logical CSS viewport width used for initial HTML page layout.
pub const HTML_DEFAULT_VIEWPORT_WIDTH: f32 = 800.0;
/// Target raster scale for crisp text & screenshot rendering (auto-clamped by VRAM budget).
const HTML_TARGET_SCALE: f64 = 1.5;
/// Maximum combined RGBA8 VRAM budget for all tiles of one HTML document (64 MiB — half of
/// `GpuConfig::image_cache_budget_bytes` so tile 0 is never LRU-evicted by lower tiles).
const HTML_MAX_DOCUMENT_VRAM_BYTES: f64 = 64.0 * 1024.0 * 1024.0;
/// Logical CSS height per rendered vertical tile.
const HTML_TILE_CSS_HEIGHT: f32 = 1536.0;
/// Safety cap on total rendered CSS document height (`24,576` CSS px = max 24 tiles).
const HTML_MAX_CSS_HEIGHT: f32 = 24_576.0;
/// Maximum number of local relative assets extracted from a remote HTML document.
pub const HTML_MAX_REMOTE_ASSETS: usize = 64;

const BROWSER_STARTUP_TIMEOUT: Duration = Duration::from_secs(12);
const CDP_IO_TIMEOUT: Duration = Duration::from_secs(15);

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

/// One rendered vertical raster tile of an HTML page.
#[derive(Debug, Clone, PartialEq)]
pub struct HtmlRenderedTile {
    pub frame: RgbaFrame,
    pub logical_y: f32,
    pub logical_w: f32,
    pub logical_h: f32,
}

/// Complete rendered HTML preview output ready for GPU upload.
#[derive(Debug, Clone, PartialEq)]
pub struct HtmlRenderedDocument {
    pub tiles: Vec<HtmlRenderedTile>,
    pub page_width: f32,
    pub page_height: f32,
}

/// Returns `true` when either `local_path` or `display_path` has an `.html` or `.htm` extension.
#[must_use]
pub fn is_html_path(local_path: &Path, display_path: &str) -> bool {
    let ext = Path::new(display_path)
        .extension()
        .or_else(|| local_path.extension())
        .and_then(|e| e.to_str());
    matches!(
        ext.map(str::to_ascii_lowercase).as_deref(),
        Some("html" | "htm")
    )
}

/// Locates an installed Chromium-family browser executable.
#[must_use]
pub fn find_chromium_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("OMAREX_HTML_BROWSER") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
            if let Some(found) = find_in_path(trimmed) {
                return Some(found);
            }
        }
    }
    for name in [
        "chromium",
        "google-chrome-stable",
        "google-chrome",
        "brave",
        "chromium-browser",
    ] {
        if let Some(found) = find_in_path(name) {
            return Some(found);
        }
    }
    None
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// RAII guard that guarantees the Chromium child process is killed & reaped and its temporary
/// `--user-data-dir` is removed on drop (even on early error or panic).
struct BrowserGuard {
    child: Option<Child>,
    profile_dir: PathBuf,
}

impl Drop for BrowserGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.profile_dir);
    }
}

/// Encodes a local filesystem path as a RFC 8089 `file://` URL with safe percent-encoding.
#[must_use]
pub fn path_to_file_url(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let mut out = String::from("file://");
    for byte in raw.as_bytes() {
        let b = *byte;
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Renders a local HTML file into crisp HiDPI vertical RGBA8 tiles using Headless Chromium CDP.
pub fn render_html_file_to_tiles(path: &Path) -> Result<HtmlRenderedDocument, String> {
    let browser_bin = find_chromium_binary().ok_or_else(|| {
        "HTML preview unavailable (no chromium/chrome/brave found in PATH); showing source."
            .to_owned()
    })?;

    let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let profile_dir =
        std::env::temp_dir().join(format!("omarex-html-cdp-{}-{seq}", std::process::id()));
    fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("failed to create Chromium profile dir: {e}"))?;

    let mut cmd = Command::new(&browser_bin);
    cmd.args([
        "--headless=new",
        "--remote-debugging-port=0",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-gpu",
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-sync",
        "--metrics-recording-only",
        "--mute-audio",
        "--hide-scrollbars",
        "--allow-file-access-from-files",
    ])
    .arg(format!("--user-data-dir={}", profile_dir.display()))
    .arg("about:blank")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {e}", browser_bin.display()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Chromium stderr pipe unavailable".to_owned())?;

    let _guard = BrowserGuard {
        child: Some(child),
        profile_dir,
    };

    let ws_url = wait_for_devtools_ws_url(stderr, BROWSER_STARTUP_TIMEOUT)?;
    let (host_port, ws_path) = parse_ws_url(&ws_url)?;
    let mut ws = LoopbackWs::connect(&host_port, &ws_path)?;

    let mut next_id: u64 = 1;
    let create_res = ws.cdp_call(
        &mut next_id,
        None,
        "Target.createTarget",
        json!({ "url": "about:blank" }),
    )?;
    let target_id = create_res
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| "CDP Target.createTarget missing targetId".to_owned())?
        .to_owned();

    let attach_res = ws.cdp_call(
        &mut next_id,
        None,
        "Target.attachToTarget",
        json!({ "targetId": target_id, "flatten": true }),
    )?;
    let session_id = attach_res
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| "CDP Target.attachToTarget missing sessionId".to_owned())?
        .to_owned();

    ws.cdp_call(&mut next_id, Some(&session_id), "Page.enable", json!({}))?;
    ws.cdp_call(
        &mut next_id,
        Some(&session_id),
        "Emulation.setDeviceMetricsOverride",
        json!({
            "width": HTML_DEFAULT_VIEWPORT_WIDTH as u32,
            "height": 900,
            "deviceScaleFactor": 1.0,
            "mobile": false,
        }),
    )?;

    let file_url = path_to_file_url(path);
    let _ = ws.cdp_call(
        &mut next_id,
        Some(&session_id),
        "Page.navigate",
        json!({ "url": file_url }),
    )?;
    ws.wait_for_event(&session_id, "Page.loadEventFired", Duration::from_secs(12))?;

    // Wait briefly for web fonts & <img> elements to finish decoding (bounded to 4s).
    let _ = ws.cdp_call(
        &mut next_id,
        Some(&session_id),
        "Runtime.evaluate",
        json!({
            "expression": "(async () => { try { if (document.fonts && document.fonts.ready) { await Promise.race([document.fonts.ready, new Promise(r => setTimeout(r, 2500))]); } } catch {} const imgs = Array.from(document.images || []); await Promise.all(imgs.map(i => i.complete ? null : new Promise(r => { i.addEventListener('load', r, { once: true }); i.addEventListener('error', r, { once: true }); setTimeout(r, 3500); }))); return true; })()",
            "awaitPromise": true,
            "returnByValue": true,
        }),
    );

    let metrics = ws.cdp_call(
        &mut next_id,
        Some(&session_id),
        "Page.getLayoutMetrics",
        json!({}),
    )?;
    let content_size = metrics
        .get("cssContentSize")
        .or_else(|| metrics.get("contentSize"));
    let raw_w = content_size
        .and_then(|c| c.get("width"))
        .and_then(Value::as_f64)
        .unwrap_or(f64::from(HTML_DEFAULT_VIEWPORT_WIDTH));
    let raw_h = content_size
        .and_then(|c| c.get("height"))
        .and_then(Value::as_f64)
        .unwrap_or(900.0);

    let page_width = (raw_w as f32).clamp(320.0, HTML_DEFAULT_VIEWPORT_WIDTH);
    let page_height = (raw_h as f32).clamp(160.0, HTML_MAX_CSS_HEIGHT);

    // Compute safe raster scale so total RGBA8 bytes across all tiles never exceed
    // `HTML_MAX_DOCUMENT_VRAM_BYTES` (prevents LRU eviction of top tiles on tall pages).
    let base_rgba_bytes = f64::from(page_width) * f64::from(page_height) * 4.0;
    let max_scale = (HTML_MAX_DOCUMENT_VRAM_BYTES / base_rgba_bytes.max(1.0)).sqrt();
    let capture_scale = HTML_TARGET_SCALE
        .min(max_scale)
        .clamp(0.5, HTML_TARGET_SCALE);

    let mut tiles = Vec::new();
    let mut y = 0.0f32;
    while y < page_height - 0.5 {
        let tile_h = (page_height - y).min(HTML_TILE_CSS_HEIGHT);
        let shot = ws.cdp_call(
            &mut next_id,
            Some(&session_id),
            "Page.captureScreenshot",
            json!({
                "format": "png",
                "captureBeyondViewport": true,
                "clip": {
                    "x": 0.0,
                    "y": f64::from(y),
                    "width": f64::from(page_width),
                    "height": f64::from(tile_h),
                    "scale": capture_scale,
                }
            }),
        )?;
        let b64 = shot
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| "CDP Page.captureScreenshot missing data".to_owned())?;
        let png_bytes =
            decode_base64(b64).map_err(|e| format!("failed to decode screenshot base64: {e}"))?;
        let img = image::load_from_memory_with_format(&png_bytes, ImageFormat::Png)
            .map_err(|e| format!("failed to decode screenshot PNG: {e}"))?;
        let frame = dynamic_image_to_rgba_frame(img);
        tiles.push(HtmlRenderedTile {
            frame,
            logical_y: y,
            logical_w: page_width,
            logical_h: tile_h,
        });
        y += tile_h;
    }

    let _ = ws.cdp_call(&mut next_id, None, "Browser.close", json!({}));

    if tiles.is_empty() {
        return Err("HTML renderer produced no tiles".to_owned());
    }
    Ok(HtmlRenderedDocument {
        tiles,
        page_width,
        page_height,
    })
}

fn wait_for_devtools_ws_url(
    stderr: std::process::ChildStderr,
    timeout: Duration,
) -> Result<String, String> {
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let reader = BufReader::new(stderr);
        let mut last_lines = Vec::new();
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    if let Some(idx) = text.find("ws://") {
                        let url = text[idx..].trim().to_owned();
                        let _ = tx.send(Ok(url));
                        return;
                    }
                    if last_lines.len() >= 8 {
                        last_lines.remove(0);
                    }
                    last_lines.push(text);
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("failed reading Chromium stderr: {e}")));
                    return;
                }
            }
        }
        let _ = tx.send(Err(format!(
            "Chromium exited without DevTools URL: {}",
            last_lines.join(" | ")
        )));
    });

    rx.recv_timeout(timeout)
        .map_err(|_| "timed out waiting for Headless Chromium DevTools port".to_owned())?
}

fn parse_ws_url(url: &str) -> Result<(String, String), String> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("unexpected DevTools URL: {url}"))?;
    let (host_port, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    Ok((host_port.to_owned(), path.to_owned()))
}

// ============================================================================
// Minimal RFC 6455 Loopback WebSocket Client for CDP (`ws://127.0.0.1:...`)
// ============================================================================

struct LoopbackWs {
    stream: TcpStream,
    buffered_events: Vec<Value>,
}

impl LoopbackWs {
    fn connect(host_port: &str, path: &str) -> Result<Self, String> {
        let mut stream = TcpStream::connect(host_port)
            .map_err(|e| format!("failed to connect CDP {host_port}: {e}"))?;
        stream
            .set_read_timeout(Some(CDP_IO_TIMEOUT))
            .map_err(|e| format!("failed to set CDP read timeout: {e}"))?;
        stream
            .set_write_timeout(Some(CDP_IO_TIMEOUT))
            .map_err(|e| format!("failed to set CDP write timeout: {e}"))?;

        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .map_err(|e| format!("failed writing WebSocket handshake: {e}"))?;

        let mut header_buf = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        while !header_buf.ends_with(b"\r\n\r\n") {
            stream
                .read_exact(&mut byte)
                .map_err(|e| format!("failed reading WebSocket handshake: {e}"))?;
            header_buf.push(byte[0]);
            if header_buf.len() > 8192 {
                return Err("WebSocket handshake header too large".to_owned());
            }
        }
        let header_str = String::from_utf8_lossy(&header_buf);
        if !header_str.starts_with("HTTP/1.1 101") {
            return Err(format!(
                "WebSocket upgrade rejected: {}",
                header_str.lines().next().unwrap_or("")
            ));
        }
        Ok(Self {
            stream,
            buffered_events: Vec::new(),
        })
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0F));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= 65535 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = [0x37u8, 0xFA, 0x21, 0x3D];
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream
            .write_all(&frame)
            .map_err(|e| format!("CDP write failed: {e}"))
    }

    fn read_text_message(&mut self) -> Result<String, String> {
        let mut assembled = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            self.stream
                .read_exact(&mut hdr)
                .map_err(|e| format!("CDP read failed: {e}"))?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = u64::from(hdr[1] & 0x7F);
            if len == 126 {
                let mut ext = [0u8; 2];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| format!("CDP read len16 failed: {e}"))?;
                len = u64::from(u16::from_be_bytes(ext));
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.stream
                    .read_exact(&mut ext)
                    .map_err(|e| format!("CDP read len64 failed: {e}"))?;
                len = u64::from_be_bytes(ext);
            }
            if len > 128 * 1024 * 1024 {
                return Err(format!("CDP frame too large ({len} bytes)"));
            }
            let mask_key = if masked {
                let mut m = [0u8; 4];
                self.stream
                    .read_exact(&mut m)
                    .map_err(|e| format!("CDP read mask failed: {e}"))?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len as usize];
            if len > 0 {
                self.stream
                    .read_exact(&mut payload)
                    .map_err(|e| format!("CDP read payload failed: {e}"))?;
            }
            if let Some(m) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }

            match opcode {
                0x8 => return Err("CDP WebSocket closed by Chromium".to_owned()),
                0x9 => {
                    // Ping -> Pong
                    self.send_frame(0xA, &payload)?;
                    continue;
                }
                0xA => continue, // Pong
                0x0..=0x2 => {
                    assembled.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(assembled)
                            .map_err(|e| format!("invalid UTF-8 from CDP: {e}"));
                    }
                }
                _ => continue,
            }
        }
    }

    fn cdp_call(
        &mut self,
        next_id: &mut u64,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let id = *next_id;
        *next_id += 1;
        let mut req = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            req["sessionId"] = Value::String(sid.to_owned());
        }
        let body = req.to_string();
        self.send_frame(0x1, body.as_bytes())?;

        loop {
            let text = self.read_text_message()?;
            let msg: Value =
                serde_json::from_str(&text).map_err(|e| format!("invalid JSON from CDP: {e}"))?;
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    return Err(format!("CDP {method} error: {err}"));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            self.buffered_events.push(msg);
        }
    }

    fn wait_for_event(
        &mut self,
        session_id: &str,
        method: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let matches_ev = |v: &Value| {
            v.get("method").and_then(Value::as_str) == Some(method)
                && v.get("sessionId").and_then(Value::as_str) == Some(session_id)
        };
        if let Some(pos) = self.buffered_events.iter().position(matches_ev) {
            self.buffered_events.remove(pos);
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let text = self.read_text_message()?;
            let msg: Value =
                serde_json::from_str(&text).map_err(|e| format!("invalid JSON from CDP: {e}"))?;
            if matches_ev(&msg) {
                return Ok(());
            }
            self.buffered_events.push(msg);
        }
        Err(format!("timed out waiting for CDP event {method}"))
    }
}

fn decode_base64(input: &str) -> Result<Vec<u8>, io::Error> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid base64 character",
                ));
            }
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}

// ============================================================================
// Relative Local Asset Reference Extraction (for Remote HTML Bundling)
// ============================================================================

/// Extracts normalized relative local asset paths referenced by an HTML document
/// (`<img src>`, `<source src>`, `<link href>`, `<script src>`, CSS `url(...)`).
///
/// External URLs (`http://`, `https://`, `//`, `data:`, `blob:`, `javascript:`, `mailto:`, `#`),
/// absolute filesystem paths, and paths that traverse above the HTML document's directory are
/// excluded for safety.
#[must_use]
pub fn extract_html_local_asset_refs(html: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len && out.len() < HTML_MAX_REMOTE_ASSETS {
        if bytes[i] == b'<' {
            let tag_start = i + 1;
            let mut j = tag_start;
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let name_start = j;
            while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
                j += 1;
            }
            let tag_name = html[name_start..j].to_ascii_lowercase();
            // Find end of opening tag (respecting quoted attribute values).
            let mut tag_end = j;
            let mut quote: Option<u8> = None;
            while tag_end < len {
                let b = bytes[tag_end];
                if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    break;
                }
                tag_end += 1;
            }
            if matches!(
                tag_name.as_str(),
                "img" | "source" | "link" | "script" | "video" | "audio"
            ) {
                let attr_slice = &html[j..tag_end.min(len)];
                let target_attr = if tag_name == "link" { "href" } else { "src" };
                if let Some(raw_val) = extract_tag_attr(attr_slice, target_attr)
                    && let Some(norm) = normalize_relative_asset_ref(&raw_val)
                    && seen.insert(norm.clone())
                {
                    out.push(norm);
                }
            }
            i = (tag_end + 1).min(len);
        } else {
            i += 1;
        }
    }

    // Also scan CSS `url(...)` references inside `<style>` or inline styles.
    let lower = html.to_ascii_lowercase();
    let mut pos = 0usize;
    while out.len() < HTML_MAX_REMOTE_ASSETS {
        let Some(rel) = lower[pos..].find("url(") else {
            break;
        };
        let start = pos + rel + 4;
        let Some(end_rel) = html[start..].find(')') else {
            break;
        };
        let raw = html[start..start + end_rel]
            .trim()
            .trim_matches(|c| c == '"' || c == '\'');
        if let Some(norm) = normalize_relative_asset_ref(raw)
            && seen.insert(norm.clone())
        {
            out.push(norm);
        }
        pos = start + end_rel + 1;
    }

    out
}

fn extract_tag_attr(attrs: &str, attr_name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
            && bytes[i] != b'>'
        {
            i += 1;
        }
        let name = &attrs[name_start..i];
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let val = if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let vstart = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                let s = &attrs[vstart..i];
                if i < len {
                    i += 1;
                }
                s
            } else {
                let vstart = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                &attrs[vstart..i]
            };
            if name.eq_ignore_ascii_case(attr_name) {
                return Some(val.trim().to_owned());
            }
        } else if i == name_start {
            i += 1;
        }
    }
    None
}

/// Normalizes a relative asset reference inside HTML (rejecting external URLs, absolute paths,
/// and parent-directory escapes). Returns a forward-slash relative path like `screenshots/01.png`.
#[must_use]
pub fn normalize_relative_asset_ref(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for scheme in [
        "http:",
        "https:",
        "data:",
        "blob:",
        "javascript:",
        "mailto:",
        "tel:",
        "file:",
    ] {
        if lower.starts_with(scheme) {
            return None;
        }
    }
    // Strip query string / fragment.
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_frag
        .split('?')
        .next()
        .unwrap_or(without_frag)
        .trim();
    if without_query.is_empty() || without_query.starts_with('/') || without_query.starts_with('\\')
    {
        return None;
    }

    let mut stack: Vec<String> = Vec::new();
    for comp in Path::new(without_query).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                if !s.is_empty() {
                    stack.push(s.to_owned());
                }
            }
            Component::ParentDir => {
                // Reject escaping above the HTML file's directory for bundle safety.
                stack.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if stack.is_empty() {
        None
    } else {
        Some(stack.join("/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_html_local_asset_refs_finds_relative_assets_and_ignores_links() {
        let html = r#"
        <!doctype html>
        <html>
          <head>
            <link rel="stylesheet" href="./styles/main.css?v=2">
            <link rel="stylesheet" href="https://cdn.example.com/reset.css">
            <style>.hero { background: url('./img/bg.png#top'); }</style>
          </head>
          <body>
            <a href="other-page.html">Other</a>
            <img src="./screenshots/01_entry.png" alt="step 1" />
            <img src="screenshots/01_entry.png" alt="dup" />
            <img src="data:image/png;base64,AAAA" />
            <img src="../../etc/passwd" />
            <script src="app/bundle.js"></script>
          </body>
        </html>
        "#;
        let refs = extract_html_local_asset_refs(html);
        assert_eq!(
            refs,
            vec![
                "styles/main.css",
                "screenshots/01_entry.png",
                "app/bundle.js",
                "img/bg.png",
            ]
        );
    }

    #[test]
    fn path_to_file_url_percent_encodes_spaces_and_unicode() {
        let url = path_to_file_url(Path::new("/tmp/my report/概要.html"));
        assert!(url.starts_with("file:///tmp/my%20report/"));
        assert!(url.ends_with(".html"));
    }

    #[test]
    fn decode_base64_roundtrips_standard_values() {
        assert_eq!(decode_base64("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(decode_base64("YWJj\nZA==").unwrap(), b"abcd");
    }

    #[test]
    fn render_html_file_to_tiles_renders_local_html_when_browser_present() {
        if find_chromium_binary().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("omarex-html-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let html_path = dir.join("sample.html");
        fs::write(
            &html_path,
            "<!doctype html><html><body style='margin:0;background:#112233;color:#fff;height:2600px'><h1>Hello OmaRex</h1></body></html>",
        )
        .unwrap();

        let rendered = render_html_file_to_tiles(&html_path).expect("render sample.html");
        assert!(
            rendered.tiles.len() >= 2,
            "expected multiple vertical tiles for 1400px page"
        );
        assert!(rendered.page_width >= 320.0);
        assert!(rendered.page_height >= 2600.0);
        assert!(rendered.tiles[0].frame.width > 0);
        assert!(rendered.tiles[0].frame.height > 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
