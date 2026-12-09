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

/// Logical CSS viewport width used for initial HTML page layout (desktop width so responsive
/// reports & grids keep desktop columns instead of collapsing into mobile layouts).
pub const HTML_DEFAULT_VIEWPORT_WIDTH: f32 = 1280.0;
/// Maximum logical CSS viewport & capture width after auto-expanding to fit wide content
/// (e.g. fixed-width boards, comparison tables, or centered wide diagrams).
pub const HTML_MAX_VIEWPORT_WIDTH: f32 = 3840.0;
/// Target raster scale for crisp text & screenshot rendering (auto-clamped by VRAM budget).
const HTML_TARGET_SCALE: f64 = 1.5;
/// Minimum raster scale floor when clamping extreme-size documents to VRAM / texture limits.
const HTML_MIN_CAPTURE_SCALE: f64 = 0.25;
/// Safe GPU 2D texture dimension ceiling per tile (well within Vulkan/Metal/DX12 limits).
const HTML_MAX_TILE_TEXTURE_PX: f64 = 8192.0;
/// Maximum number of viewport width expansion & relayout passes.
const HTML_MAX_WIDTH_EXPANSION_PASSES: usize = 2;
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

    let mut viewport_width = f64::from(HTML_DEFAULT_VIEWPORT_WIDTH);
    ws.cdp_call(&mut next_id, Some(&session_id), "Page.enable", json!({}))?;
    set_device_viewport(&mut ws, &mut next_id, &session_id, viewport_width as u32)?;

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

    // Measure true horizontal content bounds (including negative-X left overflow from
    // centered wide layouts and body horizontal padding/margin insets) and expand the
    // emulated viewport so Chromium relayouts wide documents without left/right clipping.
    let mut prev_span: Option<f64> = None;
    let mut prev_vw: Option<f64> = None;
    let mut final_bounds = measure_dom_content_bounds(&mut ws, &mut next_id, &session_id);
    for _ in 0..HTML_MAX_WIDTH_EXPANSION_PASSES {
        let Some(bounds) = final_bounds else {
            break;
        };
        let target_w = compute_expanded_viewport_width(viewport_width, bounds);
        if target_w <= viewport_width + 1.0 {
            break;
        }
        // Guard against relative full-bleed elements (e.g. `width: calc(100% + 48px)`) that
        // grow lockstep with the viewport on every resize pass.
        if let (Some(p_span), Some(p_vw)) = (prev_span, prev_vw) {
            let vw_delta = viewport_width - p_vw;
            let span_delta = bounds.content_span() - p_span;
            if vw_delta > 1.0 && span_delta >= vw_delta - 2.0 {
                break;
            }
        }
        prev_span = Some(bounds.content_span());
        prev_vw = Some(viewport_width);
        viewport_width = target_w;
        set_device_viewport(&mut ws, &mut next_id, &session_id, viewport_width as u32)?;
        wait_for_relayout_frames(&mut ws, &mut next_id, &session_id);
        final_bounds = measure_dom_content_bounds(&mut ws, &mut next_id, &session_id);
    }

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
        .unwrap_or(viewport_width);
    let raw_h = content_size
        .and_then(|c| c.get("height"))
        .and_then(Value::as_f64)
        .unwrap_or(900.0);

    let measured_right = final_bounds.map_or(0.0, |b| b.max_right.max(0.0));
    let page_width = (raw_w.max(measured_right) as f32).clamp(320.0, HTML_MAX_VIEWPORT_WIDTH);
    let page_height = (raw_h as f32).clamp(160.0, HTML_MAX_CSS_HEIGHT);

    // Compute safe raster scale so total RGBA8 bytes across all tiles never exceed
    // `HTML_MAX_DOCUMENT_VRAM_BYTES` and no tile exceeds GPU 2D texture limits.
    let capture_scale = compute_html_capture_scale(page_width, page_height);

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

#[derive(Debug, Clone, Copy, PartialEq)]
struct DomContentBounds {
    doc_scroll_width: f64,
    min_left: f64,
    max_right: f64,
    max_span: f64,
    body_inset_x: f64,
    overflows_body_inset: bool,
}

impl DomContentBounds {
    fn content_span(self) -> f64 {
        let extent = (self.max_right - self.min_left).max(0.0);
        extent.max(self.max_span).max(0.0)
    }
}

fn set_device_viewport(
    ws: &mut LoopbackWs,
    next_id: &mut u64,
    session_id: &str,
    width: u32,
) -> Result<(), String> {
    ws.cdp_call(
        next_id,
        Some(session_id),
        "Emulation.setDeviceMetricsOverride",
        json!({
            "width": width,
            "height": 900,
            "deviceScaleFactor": 1.0,
            "mobile": false,
        }),
    )?;
    Ok(())
}

fn wait_for_relayout_frames(ws: &mut LoopbackWs, next_id: &mut u64, session_id: &str) {
    let _ = ws.cdp_call(
        next_id,
        Some(session_id),
        "Runtime.evaluate",
        json!({
            "expression": "new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r(true))))",
            "awaitPromise": true,
            "returnByValue": true,
        }),
    );
}

fn measure_dom_content_bounds(
    ws: &mut LoopbackWs,
    next_id: &mut u64,
    session_id: &str,
) -> Option<DomContentBounds> {
    const JS: &str = r#"(() => {
  const docEl = document.documentElement;
  const body = document.body;
  const vw = window.innerWidth || 0;
  const docScrollWidth = Math.max(
    docEl ? docEl.scrollWidth : 0,
    body ? body.scrollWidth : 0,
    docEl ? docEl.clientWidth : 0
  );
  let bodyInsetX = 0;
  let bodyContentLeft = 0;
  let bodyContentRight = vw;
  if (body) {
    const bs = getComputedStyle(body);
    const padL = parseFloat(bs.paddingLeft) || 0;
    const padR = parseFloat(bs.paddingRight) || 0;
    const marL = parseFloat(bs.marginLeft) || 0;
    const marR = parseFloat(bs.marginRight) || 0;
    bodyInsetX = Math.max(0, padL + padR + marL + marR);
    bodyContentLeft = marL + padL;
    bodyContentRight = vw - marR - padR;
  }

  let minLeft = 0;
  let maxRight = 0;
  let maxSpan = 0;
  let overflowsBodyInset = false;

  const walk = (el, clipL, clipR) => {
    const style = getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden') return;
    if (style.position === 'fixed') return;

    const r = el.getBoundingClientRect();
    const hasBox = r.width > 0.5 && r.height > 0.5;
    const isSrTrap = r.width <= 2 && r.height <= 2 && (r.right < -10 || r.left > vw + 10);

    let effL = r.left;
    let effR = r.right;
    if (clipL !== null) effL = Math.max(effL, clipL);
    if (clipR !== null) effR = Math.min(effR, clipR);

    if (hasBox && !isSrTrap && effR > effL + 0.5) {
      if (effL < minLeft) minLeft = effL;
      if (effR > maxRight) maxRight = effR;
      const span = effR - effL;
      if (span > maxSpan) maxSpan = span;
      const mL = parseFloat(style.marginLeft) || 0;
      const mR = parseFloat(style.marginRight) || 0;
      const isNegativeMarginBleed = mL < -0.5 || mR < -0.5;
      if (
        bodyInsetX > 0 &&
        !isNegativeMarginBleed &&
        (effL < bodyContentLeft - 1 || effR > bodyContentRight + 1)
      ) {
        overflowsBodyInset = true;
      }
    }

    let nextClipL = clipL;
    let nextClipR = clipR;
    const ox = style.overflowX;
    if (ox === 'hidden' || ox === 'clip' || ox === 'scroll' || ox === 'auto') {
      nextClipL = clipL === null ? r.left : Math.max(clipL, r.left);
      nextClipR = clipR === null ? r.right : Math.min(clipR, r.right);
    }

    for (let child = el.firstElementChild; child; child = child.nextElementSibling) {
      walk(child, nextClipL, nextClipR);
    }
  };

  if (body) {
    for (let child = body.firstElementChild; child; child = child.nextElementSibling) {
      walk(child, null, null);
    }
  }

  return {
    docScrollWidth,
    minLeft,
    maxRight,
    maxSpan,
    bodyInsetX,
    overflowsBodyInset,
  };
})()"#;

    let res = ws
        .cdp_call(
            next_id,
            Some(session_id),
            "Runtime.evaluate",
            json!({
                "expression": JS,
                "returnByValue": true,
            }),
        )
        .ok()?;
    let val = res.get("result")?.get("value")?;
    Some(DomContentBounds {
        doc_scroll_width: val.get("docScrollWidth")?.as_f64()?,
        min_left: val.get("minLeft")?.as_f64()?,
        max_right: val.get("maxRight")?.as_f64()?,
        max_span: val.get("maxSpan")?.as_f64()?,
        body_inset_x: val.get("bodyInsetX")?.as_f64()?,
        overflows_body_inset: val.get("overflowsBodyInset")?.as_bool()?,
    })
}

fn compute_expanded_viewport_width(current_viewport_w: f64, bounds: DomContentBounds) -> f64 {
    let min_w = f64::from(HTML_DEFAULT_VIEWPORT_WIDTH);
    let max_w = f64::from(HTML_MAX_VIEWPORT_WIDTH);
    let mut needed = current_viewport_w.max(bounds.doc_scroll_width);

    let has_left_overflow = bounds.min_left < -0.5;
    let has_right_overflow = bounds.max_right > current_viewport_w + 0.5;
    let span = bounds.content_span();
    let inset = bounds.body_inset_x.max(0.0);

    if has_left_overflow || has_right_overflow {
        needed = needed.max(span + inset);
        if !has_left_overflow {
            needed = needed.max(bounds.max_right + inset * 0.5);
        }
    } else if bounds.overflows_body_inset {
        needed = needed.max(span + inset);
    }

    if !needed.is_finite() {
        return current_viewport_w.clamp(min_w, max_w);
    }
    needed.ceil().clamp(min_w, max_w)
}

fn compute_html_capture_scale(page_width: f32, page_height: f32) -> f64 {
    let base_rgba_bytes = f64::from(page_width) * f64::from(page_height) * 4.0;
    let vram_scale = (HTML_MAX_DOCUMENT_VRAM_BYTES / base_rgba_bytes.max(1.0)).sqrt();
    let max_tile_dim = f64::from(page_width).max(f64::from(HTML_TILE_CSS_HEIGHT.min(page_height)));
    let tex_scale = HTML_MAX_TILE_TEXTURE_PX / max_tile_dim.max(1.0);
    HTML_TARGET_SCALE
        .min(vram_scale)
        .min(tex_scale)
        .clamp(HTML_MIN_CAPTURE_SCALE, HTML_TARGET_SCALE)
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

    #[test]
    fn compute_expanded_viewport_width_handles_centered_left_overflow_and_insets() {
        // Reproduces a 1600px centered board inside a 1280px viewport (left=-160..right=1440)
        // with 24px left/right body padding (inset=48).
        let w = compute_expanded_viewport_width(
            1280.0,
            DomContentBounds {
                doc_scroll_width: 1440.0,
                min_left: -160.0,
                max_right: 1440.0,
                max_span: 1600.0,
                body_inset_x: 48.0,
                overflows_body_inset: true,
            },
        );
        assert_eq!(w, 1648.0);

        // Reproduces a 1280px centered board inside a 1280px viewport that consumes body padding.
        let w_inset = compute_expanded_viewport_width(
            1280.0,
            DomContentBounds {
                doc_scroll_width: 1280.0,
                min_left: 0.0,
                max_right: 1280.0,
                max_span: 1280.0,
                body_inset_x: 48.0,
                overflows_body_inset: true,
            },
        );
        assert_eq!(w_inset, 1328.0);

        // Normal responsive page fitting inside body inset stays at default width.
        let w_normal = compute_expanded_viewport_width(
            1280.0,
            DomContentBounds {
                doc_scroll_width: 1280.0,
                min_left: 0.0,
                max_right: 1200.0,
                max_span: 1120.0,
                body_inset_x: 48.0,
                overflows_body_inset: false,
            },
        );
        assert_eq!(w_normal, 1280.0);

        // Extreme broken CSS width is safely capped at HTML_MAX_VIEWPORT_WIDTH.
        let w_cap = compute_expanded_viewport_width(
            1280.0,
            DomContentBounds {
                doc_scroll_width: 20_000.0,
                min_left: -4000.0,
                max_right: 16_000.0,
                max_span: 20_000.0,
                body_inset_x: 0.0,
                overflows_body_inset: false,
            },
        );
        assert_eq!(w_cap, f64::from(HTML_MAX_VIEWPORT_WIDTH));
    }

    #[test]
    fn compute_html_capture_scale_respects_vram_and_texture_limits() {
        // Typical 1328x2048 document gets crisp full 1.5x scale.
        assert_eq!(compute_html_capture_scale(1328.0, 2048.0), 1.5);
        // Extreme 3840x24576 document scales down to stay within 64 MiB VRAM budget.
        let scale = compute_html_capture_scale(3840.0, 24_576.0);
        assert!((HTML_MIN_CAPTURE_SCALE..0.5).contains(&scale));
        let rgba_bytes = 3840.0 * 24_576.0 * scale * scale * 4.0;
        assert!(rgba_bytes <= HTML_MAX_DOCUMENT_VRAM_BYTES * 1.01);
        assert!(3840.0 * scale <= HTML_MAX_TILE_TEXTURE_PX);
    }

    #[test]
    fn render_html_file_to_tiles_expands_centered_wide_board_without_clipping() {
        if find_chromium_binary().is_none() {
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("omarex-html-wide-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let html_path = dir.join("wide-centered.html");
        // 1600px centered flex board with red left stripe (0..40) and blue right stripe (1560..1600)
        // inside a 24px-padded gray body: would clip on both sides under a fixed 800px/1280px viewport.
        fs::write(
            &html_path,
            r#"<!doctype html>
<html>
<head><meta charset="utf-8"><style>
  * { box-sizing: border-box; }
  body {
    margin: 0;
    padding: 24px;
    background: #dfe3e8;
    display: flex;
    flex-direction: column;
    align-items: center;
  }
  .board {
    width: 1600px;
    height: 300px;
    flex-shrink: 0;
    background: #ffffff;
    display: flex;
    justify-content: space-between;
  }
  .left-marker { width: 40px; height: 300px; background: #ff0000; }
  .right-marker { width: 40px; height: 300px; background: #0000ff; }
</style></head>
<body>
  <div class="board">
    <div class="left-marker"></div>
    <div class="right-marker"></div>
  </div>
</body>
</html>"#,
        )
        .unwrap();

        let rendered = render_html_file_to_tiles(&html_path).expect("render wide-centered.html");
        assert!(
            rendered.page_width >= 1648.0,
            "expected page_width >= 1648 (1600 + 48 padding), got {}",
            rendered.page_width
        );

        // Verify both the left red marker and right blue marker are actually present in the
        // rendered RGBA frame with preserved horizontal body padding (not clipped into negative X
        // or cut off on the right).
        let frame = &rendered.tiles[0].frame;
        let scale_x = f64::from(frame.width) / f64::from(rendered.tiles[0].logical_w);
        let scale_y = f64::from(frame.height) / f64::from(rendered.tiles[0].logical_h);
        // Sample inside `.board` (y = 24..324 CSS px -> center at CSS y = 174).
        let sample_y = ((174.0 * scale_y) as usize).min((frame.height as usize).saturating_sub(1));
        let row_offset = sample_y * (frame.width as usize) * 4;
        let mut first_red_x: Option<usize> = None;
        let mut last_blue_x: Option<usize> = None;
        for x in 0..(frame.width as usize) {
            let idx = row_offset + x * 4;
            let (r, g, b) = (frame.rgba[idx], frame.rgba[idx + 1], frame.rgba[idx + 2]);
            if r > 220 && g < 30 && b < 30 {
                first_red_x.get_or_insert(x);
            }
            if b > 220 && r < 30 && g < 30 {
                last_blue_x = Some(x);
            }
        }
        let red_x = first_red_x.expect("left red marker was clipped out of rendered frame");
        let blue_x = last_blue_x.expect("right blue marker was clipped out of rendered frame");
        let left_margin_css = (red_x as f64) / scale_x;
        let right_margin_css = ((frame.width as usize - 1 - blue_x) as f64) / scale_x;
        assert!(
            left_margin_css >= 16.0 && right_margin_css >= 16.0,
            "expected preserved ~24px body padding on both sides, got left={left_margin_css:.1}px right={right_margin_css:.1}px"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_html_file_to_tiles_uses_desktop_viewport_for_responsive_media_queries() {
        if find_chromium_binary().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "omarex-html-responsive-test-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        let html_path = dir.join("responsive.html");
        fs::write(
            &html_path,
            r#"<!doctype html>
<html>
<head><meta charset="utf-8"><style>
  * { box-sizing: border-box; }
  body { margin: 0; background: #fff; }
  .grid { display: grid; grid-template-columns: 1fr 1fr; height: 200px; }
  .left { background: #ff0000; }
  .right { background: #0000ff; }
  @media (max-width: 820px) {
    .grid { grid-template-columns: 1fr; }
  }
</style></head>
<body>
  <div class="grid">
    <div class="left"></div>
    <div class="right"></div>
  </div>
</body>
</html>"#,
        )
        .unwrap();

        let rendered = render_html_file_to_tiles(&html_path).expect("render responsive.html");
        assert!(
            rendered.page_width >= 1280.0,
            "expected desktop viewport width >= 1280, got {}",
            rendered.page_width
        );

        // Under desktop 2-column layout, y = 100 CSS px has red on the left half and blue on the right half.
        let frame = &rendered.tiles[0].frame;
        let scale_y = f64::from(frame.height) / f64::from(rendered.tiles[0].logical_h);
        let y = ((100.0 * scale_y) as usize).min((frame.height as usize).saturating_sub(1));
        let left_idx = (y * (frame.width as usize) + (frame.width as usize) / 4) * 4;
        let right_idx = (y * (frame.width as usize) + (frame.width as usize) * 3 / 4) * 4;
        assert!(
            frame.rgba[left_idx] > 220 && frame.rgba[left_idx + 2] < 30,
            "expected red in left column at desktop width"
        );
        assert!(
            frame.rgba[right_idx + 2] > 220 && frame.rgba[right_idx] < 30,
            "expected blue in right column (not collapsed by @media max-width: 820px)"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
