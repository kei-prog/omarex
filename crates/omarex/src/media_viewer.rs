//! Async local & remote File / Image / SVG / Video loading, decoding, and playback backend
//! for OmaRex's right-hand docked viewer pane.
//!
//! Designed for non-blocking integration with the main `winit` event loop:
//! - Background threads handle all disk I/O, text loading, image/SVG decoding, `ffprobe` metadata
//!   extraction, first-frame poster extraction, and streaming `ffmpeg` video playback.
//! - [`MediaViewerBackend::poll_events`] drains ready [`MediaEvent`]s without blocking.
//! - [`MediaViewerBackend::next_wakeup_instant`] computes the exact next frame deadline so `winit`
//!   only wakes and redraws when a video frame or animated GIF/WebP frame is due.
//! - Every spawned `ffmpeg`/`ffplay`/`pw-cat`/`paplay` child process is strictly tracked, killed,
//!   and reaped on pause, seek, mute, tab close, and `Drop` (never leaks zombies).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Cursor, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use notify::{Event as NotifyEvent, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Deserialize;
use tracing::{debug, warn};
use ui_chrome::{DiffGutterKind, DiffLineKind, GitDiffHunk, GitDiffLine, GitFileDiff};

/// Unique identifier for an open viewer tab managed by [`MediaViewerBackend`].
pub type ViewerTabId = u64;

/// High-bit namespace for viewer GPU textures so they never collide with Kitty image IDs
/// or `tr3x` icons (`0x7000_0000`).
pub const VIEWER_TEXTURE_KEY_BASE: u64 = 0x8000_0000_0000_0000;

/// Maximum bytes read when loading a text/code file (4 MiB).
pub const MAX_TEXT_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum bytes read into RAM for a raster image or SVG file (128 MiB).
pub const MAX_IMAGE_FILE_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum pixel dimension for decoded static/animated images and SVGs before crisp downscaling.
/// Preserves full resolution up to 8K for crisp zoom-in.
pub const MAX_IMAGE_DIMENSION: u32 = 8192;

/// Maximum decoded video frame dimensions for smooth 30-60fps GPU uploads.
pub const MAX_VIDEO_WIDTH: u32 = 1920;
pub const MAX_VIDEO_HEIGHT: u32 = 1080;

/// Safety cap on decoded animation frames for animated GIF/WebP files.
pub const MAX_ANIMATED_FRAMES: usize = 512;

/// Minimum delay enforced for animated GIF/WebP frames when the file specifies 0ms.
const MIN_ANIMATION_FRAME_DELAY: Duration = Duration::from_millis(20);

/// Maximum video playback frame rate for raw RGBA streaming.
const MAX_VIDEO_PLAYBACK_FPS: f64 = 60.0;

/// Polling wakeup cadence while background one-shot loads are pending without a custom waker.
const PENDING_LOAD_WAKEUP_INTERVAL: Duration = Duration::from_millis(16);

/// Maps a [`ViewerTabId`] into its dedicated [`gpu_renderer::ImageTextureCache`] key namespace.
#[inline]
pub const fn texture_key_for_tab(tab_id: ViewerTabId) -> u64 {
    VIEWER_TEXTURE_KEY_BASE | (tab_id & 0x7FFF_FFFF_FFFF_FFFF)
}

/// Requested media loading mode for a viewer tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    /// Infer kind from file extension (and magic bytes on fallback).
    Auto,
    /// Load as UTF-8/lossy text (with binary detection).
    Text,
    /// Decode as static/animated raster image (PNG, JPEG, WebP, GIF, BMP) or SVG.
    Image,
    /// Probe metadata, extract first-frame poster, and prepare playback via `ffprobe`/`ffmpeg`.
    Video,
    /// Probe audio metadata, extract normalized waveform peaks, and prepare audio playback.
    Audio,
    /// Probe PDF page count, rasterize target page via `pdftoppm`, and extract text via `pdftotext`.
    Pdf,
}

impl MediaKind {
    /// Classifies a path into [`MediaKind::Image`], [`MediaKind::Video`], [`MediaKind::Audio`],
    /// [`MediaKind::Pdf`], or [`MediaKind::Text`] based on its extension.
    pub fn from_path(path: &Path) -> Self {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return Self::Text;
        };
        match ext.to_ascii_lowercase().as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "svg" => Self::Image,
            "mp4" | "m4v" | "webm" | "mov" | "mkv" | "avi" | "ogv" | "flv" | "wmv" | "ts"
            | "mts" => Self::Video,
            "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "opus" | "wma" => Self::Audio,
            "pdf" => Self::Pdf,
            _ => Self::Text,
        }
    }

    /// Resolves [`MediaKind::Auto`] against `path`.
    pub fn resolve(self, path: &Path) -> Self {
        match self {
            Self::Auto => Self::from_path(path),
            other => other,
        }
    }
}

/// Tightly packed straight-alpha sRGB RGBA8 pixel buffer (`width * height * 4` bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl RgbaFrame {
    /// Expected byte length (`width * height * 4`).
    #[inline]
    pub fn expected_len(width: u32, height: u32) -> Option<usize> {
        (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
    }
}

/// One decoded frame of a static or animated image with its presentation delay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimatedFrame {
    pub frame: RgbaFrame,
    pub delay: Duration,
}

/// Decoded local inline image embedded inside a Markdown file (`![alt](src)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineMarkdownImage {
    pub src: String,
    pub width: u32,
    pub height: u32,
    pub frame: RgbaFrame,
}

/// Loaded text/code file content and metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct TextContent {
    /// Human-readable display path (remote path for remote files, local path otherwise).
    pub display_path: String,
    /// Local filesystem path if loaded from disk (used for `inotify` watching & relative links).
    pub local_path: Option<PathBuf>,
    /// Decoded lines (empty if the file is empty; compact hex preview if `is_binary`).
    pub lines: Vec<String>,
    /// Total file size on disk in bytes.
    pub file_size_bytes: u64,
    /// Pre-decoded local images referenced via `![alt](src)` in Markdown files.
    pub inline_images: Vec<InlineMarkdownImage>,
    /// Git diff/status metadata if the file resides inside a git repository.
    pub git_diff: Option<GitFileDiff>,
    /// Pre-rendered HTML vertical raster tiles (for `.html`/`.htm` files when Chromium is available).
    pub html_preview: Option<crate::html_renderer::HtmlRenderedDocument>,
    /// Non-fatal fallback notice when HTML rendering failed or Chromium is unavailable.
    pub html_preview_notice: Option<String>,
}

/// Metadata returned for a decoded raster image or SVG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageMetadata {
    /// Decoded frame width in pixels (capped at [`MAX_IMAGE_DIMENSION`]).
    pub width: u32,
    /// Decoded frame height in pixels (capped at [`MAX_IMAGE_DIMENSION`]).
    pub height: u32,
    /// Human-readable format label (e.g. `"PNG"`, `"JPEG"`, `"WebP"`, `"GIF (Animated)"`, `"SVG"`).
    pub format_label: String,
    /// Source file size in bytes.
    pub file_size_bytes: u64,
}

/// Complete decoded image output (1 frame for static/SVG, N frames for animated GIF/WebP).
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub metadata: ImageMetadata,
    pub frames: Vec<AnimatedFrame>,
}

/// Metadata extracted via `ffprobe` for a video file.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoMetadata {
    pub display_path: String,
    pub local_path: PathBuf,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    /// Output width for GPU streaming (even, capped to `MAX_VIDEO_WIDTH x MAX_VIDEO_HEIGHT`).
    pub render_width: u32,
    /// Output height for GPU streaming (even, capped to `MAX_VIDEO_WIDTH x MAX_VIDEO_HEIGHT`).
    pub render_height: u32,
    pub fps: f64,
    pub video_codec: String,
    pub has_audio: bool,
    pub file_size_bytes: u64,
}

/// Snapshot of a video tab's playback transport state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoPlaybackState {
    pub playing: bool,
    pub position_secs: f64,
    pub muted: bool,
    pub looping: bool,
}

/// Metadata and 96-bar normalized waveform peaks extracted for an audio file.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioMetadata {
    pub display_path: String,
    pub local_path: PathBuf,
    pub duration_secs: f64,
    pub codec: String,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u16>,
    pub bitrate_kbps: Option<u32>,
    pub file_size_bytes: u64,
    pub waveform_peaks: Vec<f32>,
    pub warning_banner: Option<String>,
}

/// Snapshot of an audio tab's playback transport state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioPlaybackState {
    pub playing: bool,
    pub position_secs: f64,
    pub muted: bool,
    pub looping: bool,
}

/// Metadata extracted for a PDF document and current rendered page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfMetadata {
    pub display_path: String,
    pub local_path: PathBuf,
    pub page_count: usize,
    pub current_page: usize,
    pub page_width: u32,
    pub page_height: u32,
    pub file_size_bytes: u64,
    pub page_text: Option<String>,
    pub fallback_notice: Option<String>,
}

/// Non-blocking events delivered by [`MediaViewerBackend::poll_events`].
#[derive(Debug, Clone)]
pub enum MediaEvent {
    /// A text/code file finished loading (or auto-reloaded via `notify`).
    TextLoaded {
        tab_id: ViewerTabId,
        content: TextContent,
        is_reload: bool,
    },
    /// A static or animated image/SVG finished decoding (frame 0 ready for immediate GPU upload).
    ImageLoaded {
        tab_id: ViewerTabId,
        texture_key: u64,
        generation: u64,
        metadata: ImageMetadata,
        frame: RgbaFrame,
    },
    /// Next frame of an animated GIF/WebP is ready for GPU upload.
    AnimationFrame {
        texture_key: u64,
        generation: u64,
        frame: RgbaFrame,
    },
    /// Video metadata was probed and optional first-frame poster RGBA8 was extracted.
    VideoLoaded {
        tab_id: ViewerTabId,
        texture_key: u64,
        generation: u64,
        metadata: VideoMetadata,
        poster_frame: Option<RgbaFrame>,
        state: VideoPlaybackState,
    },
    /// A newly decoded video frame (from playback or seek) is ready for GPU upload.
    VideoFrame {
        tab_id: ViewerTabId,
        texture_key: u64,
        generation: u64,
        position_secs: f64,
        frame: RgbaFrame,
        state: VideoPlaybackState,
    },
    /// Video transport state changed (e.g. paused, resumed, muted, looped, or reached EOF).
    VideoStateChanged {
        tab_id: ViewerTabId,
        state: VideoPlaybackState,
    },
    /// Audio metadata and waveform peaks finished loading.
    AudioLoaded {
        tab_id: ViewerTabId,
        metadata: AudioMetadata,
        state: AudioPlaybackState,
    },
    /// Audio transport state or playhead position updated.
    AudioStateChanged {
        tab_id: ViewerTabId,
        state: AudioPlaybackState,
    },
    /// PDF document opened and initial page rendered/extracted.
    PdfLoaded {
        tab_id: ViewerTabId,
        texture_key: u64,
        generation: u64,
        metadata: PdfMetadata,
        page_frame: Option<RgbaFrame>,
    },
    /// A different PDF page finished rendering/extracting.
    PdfPageLoaded {
        tab_id: ViewerTabId,
        texture_key: u64,
        generation: u64,
        metadata: PdfMetadata,
        page_frame: Option<RgbaFrame>,
    },
    /// Loading or decoding failed for `tab_id`.
    LoadError {
        tab_id: ViewerTabId,
        error: String,
        is_reload: bool,
    },
}

// ============================================================================
// Remote Cache Helpers (`~/.cache/omarex/viewer-remote/`)
// ============================================================================

/// Returns the viewer remote cache directory (`~/.cache/omarex/viewer-remote/`).
pub fn viewer_remote_cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("omarex")
        .join("viewer-remote")
}

// ============================================================================
// Text & Binary File Loader
// ============================================================================

/// Returns `true` if `sample` looks like binary data rather than UTF-8/ASCII text.
pub fn is_likely_binary(sample: &[u8]) -> bool {
    if sample.is_empty() {
        return false;
    }
    let slice = &sample[..sample.len().min(8192)];

    // NUL byte is a definitive binary indicator for source/text files.
    if slice.contains(&0) {
        return true;
    }

    // Trim up to 3 trailing bytes in case the 8 KiB slice split a valid UTF-8 codepoint.
    let mut utf8_end = slice.len();
    for _ in 0..3 {
        if std::str::from_utf8(&slice[..utf8_end]).is_ok() {
            break;
        }
        if utf8_end == 0 {
            break;
        }
        utf8_end -= 1;
    }

    let check_slice = &slice[..utf8_end];
    if check_slice.is_empty() {
        return false;
    }

    // Check ratio of invalid UTF-8 replacement chars if non-UTF-8.
    if std::str::from_utf8(check_slice).is_err() {
        let lossy = String::from_utf8_lossy(check_slice);
        let total_chars = lossy.chars().count().max(1);
        let replacements = lossy.chars().filter(|&c| c == '\u{FFFD}').count();
        if replacements * 10 > total_chars {
            return true;
        }
    }

    // Count unexpected ASCII control characters (allowing \t, \n, \r, \x0c, \x1b ESC).
    let ctrl_count = check_slice
        .iter()
        .filter(|&&b| b < 0x08 || (0x0E..=0x1A).contains(&b) || (0x1C..=0x1F).contains(&b))
        .count();
    ctrl_count * 100 > check_slice.len() * 15
}

/// Loads a local text file synchronously (intended to be called on a background thread),
/// enforcing [`MAX_TEXT_FILE_BYTES`], binary detection, UTF-8 lossy fallback, and line splitting.
pub fn load_text_file(path: &Path, display_path: Option<&str>) -> Result<TextContent, String> {
    let meta = fs::metadata(path).map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }

    let file_size_bytes = meta.len();

    let file = File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let cap = MAX_TEXT_FILE_BYTES as usize;
    let mut buf = Vec::with_capacity((file_size_bytes as usize).min(cap));
    let mut limited = file.take(MAX_TEXT_FILE_BYTES + 1);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;

    if buf.len() > cap {
        buf.truncate(cap);
    }

    let is_binary = is_likely_binary(&buf);
    let lines = if is_binary {
        format_binary_hex_preview(&buf, file_size_bytes)
    } else if buf.is_empty() {
        Vec::new()
    } else {
        let text = match std::str::from_utf8(&buf) {
            Ok(s) => Cow::Borrowed(s),
            Err(_) => String::from_utf8_lossy(&buf),
        };
        text.split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
            .collect()
    };

    Ok(TextContent {
        display_path: display_path
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| path.display().to_string()),
        local_path: Some(path.to_path_buf()),
        lines,
        file_size_bytes,
        inline_images: Vec::new(),
        git_diff: None,
        html_preview: None,
        html_preview_notice: None,
    })
}

fn format_binary_hex_preview(bytes: &[u8], total_size: u64) -> Vec<String> {
    const PREVIEW_BYTES: usize = 2048;
    let slice = &bytes[..bytes.len().min(PREVIEW_BYTES)];
    let mut lines = Vec::with_capacity(slice.len().div_ceil(16) + 2);
    lines.push(format!(
        "Binary file ({total_size} bytes) — showing first {} bytes:",
        slice.len()
    ));
    for (row_idx, chunk) in slice.chunks(16).enumerate() {
        let offset = row_idx * 16;
        let mut hex = String::with_capacity(48);
        let mut ascii = String::with_capacity(16);
        for i in 0..16 {
            if let Some(&b) = chunk.get(i) {
                use std::fmt::Write as _;
                let _ = write!(hex, "{b:02x} ");
                let ch = if b.is_ascii_graphic() || b == b' ' {
                    b as char
                } else {
                    '.'
                };
                ascii.push(ch);
            } else {
                hex.push_str("   ");
            }
            if i == 7 {
                hex.push(' ');
            }
        }
        lines.push(format!("{offset:08x}  {hex} |{ascii}|"));
    }
    lines
}

// ============================================================================
// Image & SVG Decoder (PNG, JPEG, WebP, GIF incl. animated, BMP, SVG)
// ============================================================================

/// Reads and decodes a local image or SVG file into RGBA8 frame(s) and metadata.
pub fn decode_image_file(path: &Path) -> Result<DecodedImage, String> {
    let meta = fs::metadata(path).map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let file_size_bytes = meta.len();
    if file_size_bytes > MAX_IMAGE_FILE_BYTES {
        return Err(format!(
            "image file too large ({file_size_bytes} bytes > {MAX_IMAGE_FILE_BYTES} byte limit)"
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let hint_ext = path.extension().and_then(|e| e.to_str());
    decode_image_bytes(&bytes, hint_ext, file_size_bytes)
}

/// Decodes in-memory image or SVG bytes into RGBA8 frame(s) and metadata.
pub fn decode_image_bytes(
    bytes: &[u8],
    hint_ext: Option<&str>,
    file_size_bytes: u64,
) -> Result<DecodedImage, String> {
    if bytes.is_empty() {
        return Err("empty image data".to_owned());
    }

    if is_svg_payload(bytes, hint_ext) {
        let (width, height, rgba, _original_width, _original_height) =
            gpu_renderer::image_pass::rasterize_svg_rgba8(bytes, MAX_IMAGE_DIMENSION)
                .map_err(|e| format!("SVG rasterization failed: {e}"))?;
        return Ok(DecodedImage {
            metadata: ImageMetadata {
                width,
                height,
                format_label: "SVG".to_owned(),
                file_size_bytes,
            },
            frames: vec![AnimatedFrame {
                frame: RgbaFrame {
                    width,
                    height,
                    rgba,
                },
                delay: Duration::ZERO,
            }],
        });
    }

    let guessed = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("failed to inspect image header: {e}"))?;
    let format = guessed
        .format()
        .or_else(|| hint_ext.and_then(ImageFormat::from_extension));

    match format {
        Some(ImageFormat::Gif) => decode_gif_bytes(bytes, file_size_bytes),
        Some(ImageFormat::WebP) => decode_webp_bytes(bytes, file_size_bytes),
        _ => decode_static_raster_bytes(bytes, format, file_size_bytes),
    }
}

fn is_svg_payload(bytes: &[u8], hint_ext: Option<&str>) -> bool {
    if hint_ext.is_some_and(|e| e.eq_ignore_ascii_case("svg")) {
        return true;
    }
    let head_len = bytes.len().min(512);
    let Ok(head) = std::str::from_utf8(&bytes[..head_len]) else {
        return false;
    };
    let trimmed = head.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
    trimmed.starts_with("<svg") || (trimmed.starts_with("<?xml") && trimmed.contains("<svg"))
}

fn decode_gif_bytes(bytes: &[u8], file_size_bytes: u64) -> Result<DecodedImage, String> {
    let decoder =
        GifDecoder::new(Cursor::new(bytes)).map_err(|e| format!("GIF decode failed: {e}"))?;
    let raw_frames = decoder
        .into_frames()
        .take(MAX_ANIMATED_FRAMES)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("GIF frame decode failed: {e}"))?;

    if raw_frames.is_empty() {
        return Err("GIF contains no frames".to_owned());
    }

    let mut frames = Vec::with_capacity(raw_frames.len());
    let mut final_w = 0u32;
    let mut final_h = 0u32;
    for raw in raw_frames {
        let delay = normalize_animation_delay(raw.delay());
        let img = DynamicImage::ImageRgba8(raw.into_buffer());
        let frame = dynamic_image_to_rgba_frame(img);
        final_w = frame.width;
        final_h = frame.height;
        frames.push(AnimatedFrame { frame, delay });
    }

    let is_animated = frames.len() > 1;
    Ok(DecodedImage {
        metadata: ImageMetadata {
            width: final_w,
            height: final_h,
            format_label: if is_animated {
                "GIF (Animated)".to_owned()
            } else {
                "GIF".to_owned()
            },
            file_size_bytes,
        },
        frames,
    })
}

fn decode_webp_bytes(bytes: &[u8], file_size_bytes: u64) -> Result<DecodedImage, String> {
    let decoder =
        WebPDecoder::new(Cursor::new(bytes)).map_err(|e| format!("WebP decode failed: {e}"))?;

    if decoder.has_animation() {
        let raw_frames = decoder
            .into_frames()
            .take(MAX_ANIMATED_FRAMES)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("animated WebP frame decode failed: {e}"))?;

        if raw_frames.is_empty() {
            return Err("animated WebP contains no frames".to_owned());
        }

        let mut frames = Vec::with_capacity(raw_frames.len());
        let mut final_w = 0u32;
        let mut final_h = 0u32;
        for raw in raw_frames {
            let delay = normalize_animation_delay(raw.delay());
            let img = DynamicImage::ImageRgba8(raw.into_buffer());
            let frame = dynamic_image_to_rgba_frame(img);
            final_w = frame.width;
            final_h = frame.height;
            frames.push(AnimatedFrame { frame, delay });
        }

        let is_animated = frames.len() > 1;
        return Ok(DecodedImage {
            metadata: ImageMetadata {
                width: final_w,
                height: final_h,
                format_label: if is_animated {
                    "WebP (Animated)".to_owned()
                } else {
                    "WebP".to_owned()
                },
                file_size_bytes,
            },
            frames,
        });
    }

    let img = DynamicImage::from_decoder(decoder)
        .map_err(|e| format!("WebP static decode failed: {e}"))?;
    let frame = dynamic_image_to_rgba_frame(img);
    Ok(DecodedImage {
        metadata: ImageMetadata {
            width: frame.width,
            height: frame.height,
            format_label: "WebP".to_owned(),
            file_size_bytes,
        },
        frames: vec![AnimatedFrame {
            frame,
            delay: Duration::ZERO,
        }],
    })
}

fn decode_static_raster_bytes(
    bytes: &[u8],
    format: Option<ImageFormat>,
    file_size_bytes: u64,
) -> Result<DecodedImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("failed to detect image format: {e}"))?;
    if reader.format().is_none()
        && let Some(fmt) = format
    {
        reader.set_format(fmt);
    }
    let effective_format = reader.format().or(format);
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("image decoder initialization failed: {e}"))?;
    let orientation = decoder.orientation().ok();
    let mut img =
        DynamicImage::from_decoder(decoder).map_err(|e| format!("image decode failed: {e}"))?;
    if let Some(orient) = orientation {
        img.apply_orientation(orient);
    }

    let frame = dynamic_image_to_rgba_frame(img);

    Ok(DecodedImage {
        metadata: ImageMetadata {
            width: frame.width,
            height: frame.height,
            format_label: format_label_for(effective_format),
            file_size_bytes,
        },
        frames: vec![AnimatedFrame {
            frame,
            delay: Duration::ZERO,
        }],
    })
}

pub(crate) fn dynamic_image_to_rgba_frame(img: DynamicImage) -> RgbaFrame {
    let w = img.width().max(1);
    let h = img.height().max(1);
    let resized = if w > MAX_IMAGE_DIMENSION || h > MAX_IMAGE_DIMENSION {
        img.resize(
            MAX_IMAGE_DIMENSION,
            MAX_IMAGE_DIMENSION,
            FilterType::Lanczos3,
        )
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    let (rw, rh) = rgba.dimensions();
    RgbaFrame {
        width: rw,
        height: rh,
        rgba: rgba.into_raw(),
    }
}

fn normalize_animation_delay(delay: image::Delay) -> Duration {
    let (numer, denom) = delay.numer_denom_ms();
    let ms = if denom == 0 {
        100
    } else {
        u64::from(numer) / u64::from(denom)
    };
    let dur = Duration::from_millis(ms);
    if dur < MIN_ANIMATION_FRAME_DELAY {
        MIN_ANIMATION_FRAME_DELAY
    } else {
        dur
    }
}

fn format_label_for(format: Option<ImageFormat>) -> String {
    match format {
        Some(ImageFormat::Png) => "PNG".to_owned(),
        Some(ImageFormat::Jpeg) => "JPEG".to_owned(),
        Some(ImageFormat::WebP) => "WebP".to_owned(),
        Some(ImageFormat::Gif) => "GIF".to_owned(),
        Some(ImageFormat::Bmp) => "BMP".to_owned(),
        Some(other) => format!("{other:?}").to_uppercase(),
        None => "Image".to_owned(),
    }
}

// ============================================================================
// Video Probing, Poster Extraction & Playback Engine (`ffprobe` + `ffmpeg`)
// ============================================================================

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    format: Option<FfprobeFormat>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
    size: Option<String>,
    bit_rate: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
    duration: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u16>,
    bit_rate: Option<String>,
    tags: Option<FfprobeTags>,
    #[serde(default)]
    side_data_list: Vec<FfprobeSideData>,
}

#[derive(Debug, Deserialize)]
struct FfprobeTags {
    rotate: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeSideData {
    rotation: Option<i32>,
}

/// Probes video metadata via `ffprobe -v quiet -print_format json -show_format -show_streams`.
pub fn probe_video_metadata(
    path: &Path,
    display_path: Option<&str>,
) -> Result<VideoMetadata, String> {
    let meta = fs::metadata(path).map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }

    let output = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run ffprobe: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }

    let parsed: FfprobeOutput = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("failed to parse ffprobe JSON: {e}"))?;

    let video_stream = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("video"))
        .ok_or_else(|| "no video stream found in file".to_owned())?;

    let audio_stream = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"));

    let mut width = video_stream.width.unwrap_or(0);
    let mut height = video_stream.height.unwrap_or(0);
    if width == 0 || height == 0 {
        return Err("video stream reported zero dimensions".to_owned());
    }

    // Account for 90°/270° rotation metadata (ffmpeg auto-rotates decoded frames by default).
    let rotation = video_stream
        .side_data_list
        .iter()
        .find_map(|sd| sd.rotation)
        .or_else(|| {
            video_stream
                .tags
                .as_ref()
                .and_then(|t| t.rotate.as_deref())
                .and_then(|r| r.parse::<i32>().ok())
        })
        .unwrap_or(0);
    if rotation.abs() % 180 == 90 {
        std::mem::swap(&mut width, &mut height);
    }

    let fps = video_stream
        .avg_frame_rate
        .as_deref()
        .and_then(parse_ffprobe_rate)
        .or_else(|| {
            video_stream
                .r_frame_rate
                .as_deref()
                .and_then(parse_ffprobe_rate)
        })
        .unwrap_or(30.0)
        .clamp(1.0, 120.0);

    let duration_secs = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| {
            video_stream
                .duration
                .as_deref()
                .and_then(|s| s.parse::<f64>().ok())
        })
        .filter(|d| d.is_finite() && *d >= 0.0)
        .unwrap_or(0.0);

    let file_size_bytes = parsed
        .format
        .as_ref()
        .and_then(|f| f.size.as_deref())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(meta.len());

    let (render_width, render_height) = compute_video_render_dims(width, height);
    let video_codec = format_codec_name(video_stream.codec_name.as_deref().unwrap_or("video"));

    Ok(VideoMetadata {
        display_path: display_path
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| path.display().to_string()),
        local_path: path.to_path_buf(),
        duration_secs,
        width,
        height,
        render_width,
        render_height,
        fps,
        video_codec,
        has_audio: audio_stream.is_some(),
        file_size_bytes,
    })
}

fn parse_ffprobe_rate(raw: &str) -> Option<f64> {
    if let Some((n, d)) = raw.split_once('/') {
        let num = n.parse::<f64>().ok()?;
        let den = d.parse::<f64>().ok()?;
        if den > 0.0 && num > 0.0 && num.is_finite() && den.is_finite() {
            return Some(num / den);
        }
        None
    } else {
        let v = raw.parse::<f64>().ok()?;
        (v > 0.0 && v.is_finite()).then_some(v)
    }
}

fn compute_video_render_dims(width: u32, height: u32) -> (u32, u32) {
    let w = width.max(2) as f64;
    let h = height.max(2) as f64;
    let scale = (MAX_VIDEO_WIDTH as f64 / w)
        .min(MAX_VIDEO_HEIGHT as f64 / h)
        .min(1.0);
    let mut rw = (w * scale).round().max(2.0) as u32;
    let mut rh = (h * scale).round().max(2.0) as u32;
    // Keep even dimensions for clean scaler compatibility.
    if !rw.is_multiple_of(2) {
        rw = (rw - 1).max(2);
    }
    if !rh.is_multiple_of(2) {
        rh = (rh - 1).max(2);
    }
    (rw, rh)
}

fn format_codec_name(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "h264" | "avc1" => "H.264".to_owned(),
        "hevc" | "h265" => "H.265".to_owned(),
        "vp8" => "VP8".to_owned(),
        "vp9" => "VP9".to_owned(),
        "av1" => "AV1".to_owned(),
        "aac" => "AAC".to_owned(),
        "opus" => "Opus".to_owned(),
        "mp3" => "MP3".to_owned(),
        other => other.to_ascii_uppercase(),
    }
}

/// Extracts a single RGBA8 video frame at `seek_secs` scaled to `width x height`.
/// Guarantees the `ffmpeg` child process is cleanly killed and reaped before returning.
pub fn extract_video_frame_rgba(
    path: &Path,
    seek_secs: f64,
    width: u32,
    height: u32,
) -> Result<RgbaFrame, String> {
    let frame_bytes = RgbaFrame::expected_len(width, height)
        .ok_or_else(|| format!("invalid video frame dimensions {width}x{height}"))?;

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    if seek_secs > 0.001 && seek_secs.is_finite() {
        cmd.args(["-ss", &format!("{seek_secs:.3}")]);
    }
    cmd.arg("-i")
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={width}:{height}:flags=lanczos"),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn ffmpeg for poster frame: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg stdout pipe unavailable".to_owned())?;

    let mut buf = vec![0u8; frame_bytes];
    let read_res = stdout.read_exact(&mut buf);
    drop(stdout);
    kill_and_reap(&mut child);

    read_res.map_err(|e| format!("failed to read decoded video frame: {e}"))?;
    Ok(RgbaFrame {
        width,
        height,
        rgba: buf,
    })
}

/// Computes sampled `(mean_luma, std_dev_luma)` in `[0.0, 255.0]` over up to ~2048 evenly spaced
/// pixels of `frame`.
fn frame_luma_stats(frame: &RgbaFrame) -> (f64, f64) {
    let pixel_count = frame.rgba.len() / 4;
    if pixel_count == 0 {
        return (0.0, 0.0);
    }
    let step = (pixel_count / 2048).max(1);
    let mut count = 0usize;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;

    let mut idx = 0usize;
    while idx < pixel_count {
        let base = idx * 4;
        let r = f64::from(frame.rgba[base]);
        let g = f64::from(frame.rgba[base + 1]);
        let b = f64::from(frame.rgba[base + 2]);
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        sum += luma;
        sum_sq += luma * luma;
        count += 1;
        idx += step;
    }

    if count == 0 {
        return (0.0, 0.0);
    }
    let mean = sum / (count as f64);
    let variance = (sum_sq / (count as f64) - mean * mean).max(0.0);
    (mean, variance.sqrt())
}

/// Returns `true` when `frame` is near-black and low-contrast (e.g. a fade-in-from-black frame
/// at `t = 0.0s`), while returning `false` for dark-themed frames that contain crisp UI/text
/// contrast.
pub fn frame_is_near_black_or_flat(frame: &RgbaFrame) -> bool {
    let (mean, std_dev) = frame_luma_stats(frame);
    mean < 18.0 && std_dev < 10.0
}

/// Extracts a representative RGBA8 poster frame for a newly opened video.
///
/// Always tries `t = 0.0s` first. If that frame is near-black / low-contrast (such as videos
/// starting with a fade-in from black) and `duration_secs > 1.0`, probes representative
/// early timestamps (e.g. `(duration * 0.12).clamp(1.0, 3.0)` and `(duration * 0.25).clamp(2.0, 6.0)`)
/// and selects the first clear frame (or highest-contrast candidate), while playback position
/// remains `0.0s`.
pub fn extract_representative_poster_rgba(
    path: &Path,
    duration_secs: f64,
    width: u32,
    height: u32,
) -> Result<RgbaFrame, String> {
    let first = extract_video_frame_rgba(path, 0.0, width, height)?;
    if !frame_is_near_black_or_flat(&first) || !duration_secs.is_finite() || duration_secs <= 1.0 {
        return Ok(first);
    }

    let t1 = (duration_secs * 0.12)
        .clamp(1.0, 3.0)
        .min((duration_secs * 0.5).max(0.25));
    let t2 = (duration_secs * 0.25)
        .clamp(2.0, 6.0)
        .min((duration_secs * 0.75).max(0.5));

    let score = |frame: &RgbaFrame| -> f64 {
        let (mean, std_dev) = frame_luma_stats(frame);
        std_dev + 0.15 * mean
    };

    let mut best = first;
    let mut best_score = score(&best);

    let mut candidates = Vec::with_capacity(2);
    if t1 > 0.05 && t1 < duration_secs {
        candidates.push(t1);
    }
    if t2 > 0.05 && t2 < duration_secs && (t2 - t1).abs() > 0.25 {
        candidates.push(t2);
    }

    for ts in candidates {
        if let Ok(cand) = extract_video_frame_rgba(path, ts, width, height) {
            if !frame_is_near_black_or_flat(&cand) {
                return Ok(cand);
            }
            let cand_score = score(&cand);
            if cand_score > best_score {
                best = cand;
                best_score = cand_score;
            }
        }
    }

    Ok(best)
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Active OS process topology for [`AudioPlayer`].
/// Eliminates the impossible `(primary: None, secondary: Some(_))` state.
enum AudioBackendProcess {
    /// Single-process player (`ffplay`).
    Single(Child),
    /// Two-process PCM pipeline (`ffmpeg` stdout piped into `pw-cat`/`paplay` stdin).
    Pipeline { sink: Child, decoder: Child },
}

/// RAII wrapper around an audio playback process (either `ffplay` or `ffmpeg | pw-cat/paplay`).
/// Always kills and reaps every child process on [`AudioPlayer::stop`] and [`Drop`].
struct AudioPlayer {
    process: Option<AudioBackendProcess>,
}

impl AudioPlayer {
    /// Attempts to start synced audio playback at `start_secs`.
    /// Returns `None` gracefully if no audio player works (e.g. headless mode or no PipeWire).
    fn spawn(path: &Path, start_secs: f64) -> Option<Self> {
        let seek = format!("{:.3}", start_secs.max(0.0));

        // 1. Prefer `ffplay -nodisp -vn -autoexit -loglevel quiet` (single process, native sync).
        if let Ok(mut child) = Command::new("ffplay")
            .args([
                "-nodisp",
                "-vn",
                "-autoexit",
                "-loglevel",
                "quiet",
                "-ss",
                &seek,
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            // Confirm it didn't immediately crash due to missing audio sink / headless env.
            if matches!(child.try_wait(), Ok(Some(status)) if !status.success()) {
                let _ = child.wait();
            } else {
                return Some(Self {
                    process: Some(AudioBackendProcess::Single(child)),
                });
            }
        }

        // 2. Fallback: pipe `ffmpeg` PCM into PipeWire (`pw-cat`) or PulseAudio (`paplay`).
        for (sink_bin, sink_args) in [
            (
                "pw-cat",
                &[
                    "--playback",
                    "--raw",
                    "--rate",
                    "48000",
                    "--channels",
                    "2",
                    "--format",
                    "s16",
                    "-",
                ][..],
            ),
            (
                "paplay",
                &["--raw", "--rate=48000", "--channels=2", "--format=s16le"][..],
            ),
        ] {
            let Ok(mut decoder) = Command::new("ffmpeg")
                .args([
                    "-nostdin",
                    "-hide_banner",
                    "-loglevel",
                    "quiet",
                    "-ss",
                    &seek,
                    "-i",
                ])
                .arg(path)
                .args(["-vn", "-f", "s16le", "-ac", "2", "-ar", "48000", "pipe:1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };

            let Some(pcm_out) = decoder.stdout.take() else {
                kill_and_reap(&mut decoder);
                continue;
            };

            match Command::new(sink_bin)
                .args(sink_args)
                .stdin(Stdio::from(pcm_out))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(sink) => {
                    return Some(Self {
                        process: Some(AudioBackendProcess::Pipeline { sink, decoder }),
                    });
                }
                Err(_) => {
                    kill_and_reap(&mut decoder);
                }
            }
        }

        debug!("no usable Linux audio output available; falling back to silent video playback");
        None
    }

    fn is_running(&mut self) -> bool {
        let running = match self.process.as_mut() {
            Some(AudioBackendProcess::Single(child)) => matches!(child.try_wait(), Ok(None)),
            Some(AudioBackendProcess::Pipeline { sink, .. }) => {
                matches!(sink.try_wait(), Ok(None))
            }
            None => false,
        };
        if !running && self.process.is_some() {
            self.stop();
        }
        running
    }

    fn stop(&mut self) {
        if let Some(proc) = self.process.take() {
            match proc {
                AudioBackendProcess::Single(mut child) => kill_and_reap(&mut child),
                AudioBackendProcess::Pipeline {
                    mut sink,
                    mut decoder,
                } => {
                    kill_and_reap(&mut sink);
                    kill_and_reap(&mut decoder);
                }
            }
        }
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

// ============================================================================
// Explicit Playback Control FSM & `MediaPlaybackConcurrency.tla` Trace Model
// ============================================================================

/// Explicit concurrency control state machine and `MediaPlaybackConcurrency.tla` conformance
/// trace model shared between live `ActiveVideoPlayback` workers and deterministic tests.
pub mod playback_fsm {
    use std::path::Path;

    /// Outcome of the playback worker attempting to install a newly spawned audio player
    /// under the unified [`PlaybackControl`] lock.
    #[derive(Debug)]
    pub enum WorkerAudioInstall<A> {
        /// `stop()` fired while audio was spawning — discard `audio` and exit worker immediately.
        AbortStopped { discard: Option<A> },
        /// `set_muted(true)` fired while audio was spawning — discard `audio` and run silently.
        DiscardMuted { discard: Option<A> },
        /// UI unmute already installed an audio player concurrently — discard duplicate.
        AlreadyPresent { discard: Option<A> },
        /// Installed cleanly into [`PlaybackControl::audio_player`].
        Installed { active: bool },
    }

    /// Outcome of the playback worker attempting to install a newly spawned `ffmpeg` child
    /// under the unified [`PlaybackControl`] lock.
    #[derive(Debug)]
    pub enum WorkerVideoInstall<V, A> {
        /// `stop()` fired while `ffmpeg` was spawning — kill/reap immediately and exit worker.
        AbortStopped {
            discard_video: V,
            discard_audio: Option<A>,
        },
        /// Installed cleanly into [`PlaybackControl::video_child`].
        Installed { replaced_video: Option<V> },
    }

    /// Outcome of the first phase of UI `set_muted(muted)` under [`PlaybackControl`].
    #[derive(Debug)]
    pub enum UiMuteBegin<A> {
        NoChange,
        Muted { stop_audio: Option<A> },
        UnmutedSpawnNeeded,
        UnmutedNoSpawn,
    }

    /// Outcome of installing a newly spawned audio player from UI `set_muted(false)`.
    #[derive(Debug)]
    pub enum UiAudioInstall<A> {
        /// Playback stopped, worker exited at EOF, or re-muted while spawning — discard audio!
        Discarded { discard: Option<A> },
        /// Installed cleanly into [`PlaybackControl::audio_player`].
        Installed { active: bool, replaced: Option<A> },
    }

    /// Single synchronized control block guarding video/audio process ownership against
    /// `set_muted` / `stop` / EOF worker races (matching `MediaPlaybackConcurrency.tla`).
    #[derive(Debug)]
    pub struct PlaybackControl<V, A> {
        pub stopped: bool,
        pub muted: bool,
        pub worker_exited: bool,
        pub video_child: Option<V>,
        pub audio_player: Option<A>,
    }

    impl<V, A> PlaybackControl<V, A> {
        #[must_use]
        pub fn new(muted: bool) -> Self {
            Self {
                stopped: false,
                muted,
                worker_exited: false,
                video_child: None,
                audio_player: None,
            }
        }

        /// Checks whether the worker should stop or spawn audio at loop entry.
        pub fn worker_begin_audio_check(&mut self, has_audio: bool) -> (bool, bool, Option<A>) {
            if self.stopped {
                (true, false, self.audio_player.take())
            } else if has_audio && !self.muted {
                (false, true, None)
            } else {
                (false, false, self.audio_player.take())
            }
        }

        /// Atomically re-checks `stopped` and `muted` before storing a worker-spawned audio player.
        pub fn worker_install_audio(&mut self, spawned: Option<A>) -> WorkerAudioInstall<A> {
            if self.stopped {
                WorkerAudioInstall::AbortStopped { discard: spawned }
            } else if self.muted {
                WorkerAudioInstall::DiscardMuted { discard: spawned }
            } else if self.audio_player.is_some() {
                WorkerAudioInstall::AlreadyPresent { discard: spawned }
            } else {
                let active = spawned.is_some();
                self.audio_player = spawned;
                WorkerAudioInstall::Installed { active }
            }
        }

        /// Atomically re-checks `stopped` before storing a worker-spawned `ffmpeg` process.
        pub fn worker_install_video(&mut self, child: V) -> WorkerVideoInstall<V, A> {
            if self.stopped {
                WorkerVideoInstall::AbortStopped {
                    discard_video: child,
                    discard_audio: self.audio_player.take(),
                }
            } else {
                let replaced_video = self.video_child.replace(child);
                WorkerVideoInstall::Installed { replaced_video }
            }
        }

        /// Marks the worker exited and returns any remaining processes for reaping outside the lock.
        pub fn worker_mark_exited(&mut self) -> (Option<V>, Option<A>, bool) {
            self.worker_exited = true;
            (
                self.video_child.take(),
                self.audio_player.take(),
                self.stopped,
            )
        }

        /// Updates `muted` under the lock and returns any audio to stop or whether to spawn audio.
        pub fn ui_begin_set_muted(&mut self, muted: bool, has_audio: bool) -> UiMuteBegin<A> {
            if self.muted == muted {
                return UiMuteBegin::NoChange;
            }
            self.muted = muted;
            if muted {
                UiMuteBegin::Muted {
                    stop_audio: self.audio_player.take(),
                }
            } else if has_audio && !self.stopped && !self.worker_exited {
                UiMuteBegin::UnmutedSpawnNeeded
            } else {
                UiMuteBegin::UnmutedNoSpawn
            }
        }

        /// Atomically re-checks `!stopped && !worker_exited && !muted` before storing UI-spawned audio.
        pub fn ui_install_unmuted_audio(&mut self, spawned: Option<A>) -> UiAudioInstall<A> {
            if self.stopped || self.worker_exited || self.muted {
                UiAudioInstall::Discarded { discard: spawned }
            } else {
                let active = spawned.is_some();
                let replaced = std::mem::replace(&mut self.audio_player, spawned);
                UiAudioInstall::Installed { active, replaced }
            }
        }

        /// Marks playback stopped and extracts any audio player for immediate termination.
        pub fn ui_request_stop(&mut self) -> Option<A> {
            self.stopped = true;
            self.audio_player.take()
        }
    }

    /// Worker lifecycle phase matching `MediaPlaybackConcurrency.tla`.
    #[allow(dead_code)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WorkerPhase {
        Idle,
        SpawningAudio,
        SpawningFfmpeg,
        Running,
        Exited,
    }

    #[allow(dead_code)]
    impl WorkerPhase {
        #[must_use]
        pub const fn as_tla_str(self) -> &'static str {
            match self {
                Self::Idle => "Idle",
                Self::SpawningAudio => "SpawningAudio",
                Self::SpawningFfmpeg => "SpawningFfmpeg",
                Self::Running => "Running",
                Self::Exited => "Exited",
            }
        }
    }

    /// Deterministic model driving [`PlaybackControl`] and paused seek sequence filtering
    /// with optional JSONL trace output for `everystate conform` (`MediaPlaybackConcurrency.tla`).
    #[allow(dead_code)]
    pub struct PlaybackConcurrencyModel {
        worker_phase: WorkerPhase,
        control: PlaybackControl<(), ()>,
        ui_joined_worker: bool,
        seek_seq: u64,
        applied_pos: u64,
        in_flight_seeks: Vec<u64>,
        audio_while_muted_or_stopped: bool,
        orphan_ffmpeg_on_stop: bool,
        seek_rewound: bool,
        trace: Option<Vec<serde_json::Value>>,
    }

    impl Default for PlaybackConcurrencyModel {
        fn default() -> Self {
            Self::new()
        }
    }

    #[allow(dead_code)]
    impl PlaybackConcurrencyModel {
        #[must_use]
        pub fn new() -> Self {
            Self {
                worker_phase: WorkerPhase::Idle,
                control: PlaybackControl::new(false),
                ui_joined_worker: false,
                seek_seq: 0,
                applied_pos: 0,
                in_flight_seeks: Vec::new(),
                audio_while_muted_or_stopped: false,
                orphan_ffmpeg_on_stop: false,
                seek_rewound: false,
                trace: None,
            }
        }

        /// Creates a model with JSONL trace recording enabled and records the initial state.
        #[must_use]
        pub fn new_with_trace() -> Self {
            let mut model = Self::new();
            model.enable_trace();
            model
        }

        /// Enables JSONL trace recording and records the current state as the initial observation.
        pub fn enable_trace(&mut self) {
            let init = serde_json::json!({ "state": self.snapshot_json() });
            self.trace = Some(vec![init]);
        }

        fn snapshot_json(&self) -> serde_json::Value {
            serde_json::json!({
                "workerPhase": self.worker_phase.as_tla_str(),
                "stopRequested": self.control.stopped,
                "muted": self.control.muted,
                "audioRunning": self.control.audio_player.is_some(),
                "ffmpegRunning": self.control.video_child.is_some(),
                "uiJoinedWorker": self.ui_joined_worker,
                "seekSeq": self.seek_seq,
                "appliedPos": self.applied_pos,
                "inFlightSeeks": self.in_flight_seeks,
                "audioWhileMutedOrStopped": self.audio_while_muted_or_stopped,
                "orphanFfmpegOnStop": self.orphan_ffmpeg_on_stop,
                "seekRewound": self.seek_rewound,
            })
        }

        fn record_action(&mut self, action: &str) {
            if self.trace.is_none() {
                return;
            }
            let state = self.snapshot_json();
            if let Some(ref mut trace) = self.trace {
                trace.push(serde_json::json!({
                    "action": action,
                    "state": state,
                }));
            }
        }

        /// Records an observation for the `\E`-quantified parameterized action
        /// `SeekWorkerComplete(s)` in `MediaPlaybackConcurrency.tla`. `everystate conform`
        /// validates quantified steps via `Next` against the full `state` snapshot.
        fn record_quantified_step(&mut self, label: &str, args: serde_json::Value) {
            if self.trace.is_none() {
                return;
            }
            let state = self.snapshot_json();
            if let Some(ref mut trace) = self.trace {
                trace.push(serde_json::json!({
                    "label": label,
                    "args": args,
                    "state": state,
                }));
            }
        }

        /// `MediaPlaybackConcurrency.tla` action `WorkerBeginAudioSpawn`.
        pub fn worker_begin_audio_spawn(&mut self) -> bool {
            if self.worker_phase != WorkerPhase::Idle {
                return false;
            }
            let (stopped, spawn_audio, _) = self.control.worker_begin_audio_check(true);
            if stopped || !spawn_audio {
                return false;
            }
            self.worker_phase = WorkerPhase::SpawningAudio;
            self.record_action("WorkerBeginAudioSpawn");
            true
        }

        /// `MediaPlaybackConcurrency.tla` action `WorkerStoreAudio`.
        pub fn worker_store_audio(&mut self) -> bool {
            if self.worker_phase != WorkerPhase::SpawningAudio {
                return false;
            }
            match self.control.worker_install_audio(Some(())) {
                WorkerAudioInstall::AbortStopped { .. } => {
                    let _ = self.control.worker_mark_exited();
                    self.worker_phase = WorkerPhase::Exited;
                }
                WorkerAudioInstall::DiscardMuted { .. }
                | WorkerAudioInstall::AlreadyPresent { .. }
                | WorkerAudioInstall::Installed { .. } => {
                    self.worker_phase = WorkerPhase::SpawningFfmpeg;
                }
            }
            self.record_action("WorkerStoreAudio");
            true
        }

        /// `MediaPlaybackConcurrency.tla` action `WorkerStoreFfmpeg`.
        pub fn worker_store_ffmpeg(&mut self) -> bool {
            if self.worker_phase != WorkerPhase::SpawningFfmpeg {
                return false;
            }
            match self.control.worker_install_video(()) {
                WorkerVideoInstall::AbortStopped { .. } => {
                    let _ = self.control.worker_mark_exited();
                    self.worker_phase = WorkerPhase::Exited;
                }
                WorkerVideoInstall::Installed { .. } => {
                    self.worker_phase = WorkerPhase::Running;
                }
            }
            self.record_action("WorkerStoreFfmpeg");
            true
        }

        /// `MediaPlaybackConcurrency.tla` action `WorkerExit`.
        pub fn worker_exit(&mut self) -> bool {
            if self.worker_phase != WorkerPhase::Running {
                return false;
            }
            let _ = self.control.worker_mark_exited();
            self.worker_phase = WorkerPhase::Exited;
            self.record_action("WorkerExit");
            true
        }

        /// `MediaPlaybackConcurrency.tla` action `UiMute`.
        pub fn ui_mute(&mut self) -> bool {
            if self.control.stopped
                || self.control.muted
                || !matches!(
                    self.worker_phase,
                    WorkerPhase::SpawningAudio | WorkerPhase::SpawningFfmpeg | WorkerPhase::Running
                )
            {
                return false;
            }
            let _ = self.control.ui_begin_set_muted(true, true);
            self.record_action("UiMute");
            true
        }

        /// `MediaPlaybackConcurrency.tla` action `UiUnmute`.
        pub fn ui_unmute(&mut self) -> bool {
            if self.control.stopped
                || !self.control.muted
                || !matches!(
                    self.worker_phase,
                    WorkerPhase::SpawningAudio
                        | WorkerPhase::SpawningFfmpeg
                        | WorkerPhase::Running
                        | WorkerPhase::Exited
                )
            {
                return false;
            }
            if matches!(
                self.control.ui_begin_set_muted(false, true),
                UiMuteBegin::UnmutedSpawnNeeded
            ) {
                let _ = self.control.ui_install_unmuted_audio(Some(()));
            }
            self.record_action("UiUnmute");
            true
        }

        /// `MediaPlaybackConcurrency.tla` action `UiStop`.
        pub fn ui_stop(&mut self) -> bool {
            if self.control.stopped
                || !matches!(
                    self.worker_phase,
                    WorkerPhase::SpawningAudio | WorkerPhase::SpawningFfmpeg | WorkerPhase::Running
                )
            {
                return false;
            }
            let _ = self.control.ui_request_stop();
            self.control.video_child = None;
            self.record_action("UiStop");
            true
        }

        /// `MediaPlaybackConcurrency.tla` action `UiPausedSeek`.
        pub fn ui_paused_seek(&mut self) -> u64 {
            self.seek_seq = self.seek_seq.saturating_add(1);
            let next = self.seek_seq;
            self.applied_pos = next;
            self.in_flight_seeks.push(next);
            self.in_flight_seeks.sort_unstable();
            self.record_action("UiPausedSeek");
            next
        }

        /// `MediaPlaybackConcurrency.tla` action `SeekWorkerComplete(s)`.
        pub fn seek_worker_complete(&mut self, s: u64) -> bool {
            let Some(pos) = self.in_flight_seeks.iter().position(|&v| v == s) else {
                return false;
            };
            self.in_flight_seeks.remove(pos);
            if s == self.seek_seq {
                if s < self.applied_pos {
                    self.seek_rewound = true;
                }
                self.applied_pos = s;
            }
            self.record_quantified_step("SeekWorkerComplete", serde_json::json!([s]));
            true
        }

        #[must_use]
        pub fn worker_phase(&self) -> WorkerPhase {
            self.worker_phase
        }

        #[must_use]
        pub fn is_stopped(&self) -> bool {
            self.control.stopped
        }

        #[must_use]
        pub fn is_muted(&self) -> bool {
            self.control.muted
        }

        #[must_use]
        pub fn audio_running(&self) -> bool {
            self.control.audio_player.is_some()
        }

        #[must_use]
        pub fn ffmpeg_running(&self) -> bool {
            self.control.video_child.is_some()
        }

        #[must_use]
        pub fn seek_seq(&self) -> u64 {
            self.seek_seq
        }

        #[must_use]
        pub fn applied_pos(&self) -> u64 {
            self.applied_pos
        }

        #[must_use]
        pub fn has_safety_violation(&self) -> bool {
            self.audio_while_muted_or_stopped || self.orphan_ffmpeg_on_stop || self.seek_rewound
        }

        #[must_use]
        pub fn trace_observations(&self) -> &[serde_json::Value] {
            self.trace.as_deref().unwrap_or(&[])
        }

        /// Formats recorded observations as JSON Lines for `everystate conform`.
        #[must_use]
        pub fn to_jsonl(&self) -> String {
            let mut out = String::new();
            for entry in self.trace_observations() {
                if let Ok(line) = serde_json::to_string(entry) {
                    out.push_str(&line);
                    out.push('\n');
                }
            }
            out
        }

        /// Writes recorded JSONL observations to `path`.
        pub fn write_jsonl(&self, path: &Path) -> std::io::Result<()> {
            std::fs::write(path, self.to_jsonl())
        }
    }
}

type LivePlaybackControl = playback_fsm::PlaybackControl<Child, AudioPlayer>;

/// Latest-frame bounded slot shared between a video worker thread and [`MediaViewerBackend`].
struct VideoFrameSlot {
    latest_frame: Option<(RgbaFrame, f64)>,
    next_frame_due: Option<Instant>,
    position_secs: f64,
    ended: bool,
    audio_active: bool,
    state_dirty: bool,
}

/// Active background streaming `ffmpeg` playback session for one video tab.
struct ActiveVideoPlayback {
    control: Arc<(Mutex<LivePlaybackControl>, Condvar)>,
    slot: Arc<Mutex<VideoFrameSlot>>,
    looping: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ActiveVideoPlayback {
    fn start(
        meta: VideoMetadata,
        start_secs: f64,
        muted: bool,
        looping: bool,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> io::Result<Self> {
        let control = Arc::new((Mutex::new(LivePlaybackControl::new(muted)), Condvar::new()));
        let looping_flag = Arc::new(AtomicBool::new(looping));

        let slot = Arc::new(Mutex::new(VideoFrameSlot {
            latest_frame: None,
            next_frame_due: Some(Instant::now()),
            position_secs: start_secs,
            ended: false,
            audio_active: false,
            state_dirty: false,
        }));

        let worker_control = Arc::clone(&control);
        let worker_slot = Arc::clone(&slot);
        let worker_loop = Arc::clone(&looping_flag);

        let handle = thread::Builder::new()
            .name("omarex-video-play".to_owned())
            .spawn(move || {
                run_video_playback_loop(
                    meta,
                    start_secs,
                    worker_control,
                    worker_slot,
                    worker_loop,
                    waker,
                );
            })?;

        Ok(Self {
            control,
            slot,
            looping: looping_flag,
            handle: Some(handle),
        })
    }

    fn set_looping(&self, looping: bool) {
        self.looping.store(looping, Ordering::SeqCst);
    }

    fn set_muted(&self, path: &Path, has_audio: bool, muted: bool) {
        let begin = {
            let (lock, _) = &*self.control;
            let mut ctrl = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ctrl.ui_begin_set_muted(muted, has_audio)
        };

        match begin {
            playback_fsm::UiMuteBegin::NoChange => {}
            playback_fsm::UiMuteBegin::Muted { stop_audio } => {
                if let Some(mut player) = stop_audio {
                    player.stop();
                }
                if let Ok(mut s) = self.slot.lock() {
                    s.audio_active = false;
                    s.state_dirty = true;
                }
            }
            playback_fsm::UiMuteBegin::UnmutedNoSpawn => {
                if let Ok(mut s) = self.slot.lock() {
                    s.audio_active = false;
                    s.state_dirty = true;
                }
            }
            playback_fsm::UiMuteBegin::UnmutedSpawnNeeded => {
                let pos = self.slot.lock().map(|s| s.position_secs).unwrap_or(0.0);
                let spawned = AudioPlayer::spawn(path, pos);
                let outcome = {
                    let (lock, _) = &*self.control;
                    let mut ctrl = lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    ctrl.ui_install_unmuted_audio(spawned)
                };
                let active = match outcome {
                    playback_fsm::UiAudioInstall::Discarded { discard } => {
                        if let Some(mut p) = discard {
                            p.stop();
                        }
                        false
                    }
                    playback_fsm::UiAudioInstall::Installed { active, replaced } => {
                        if let Some(mut old) = replaced {
                            old.stop();
                        }
                        active
                    }
                };
                if let Ok(mut s) = self.slot.lock() {
                    s.audio_active = active;
                    s.state_dirty = true;
                }
            }
        }
    }

    /// Immediately terminates all child processes, wakes any sleep, reaps children, and joins thread.
    fn stop(&mut self) {
        let audio_to_stop = {
            let (lock, cv) = &*self.control;
            let mut ctrl = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let audio = ctrl.ui_request_stop();
            // Kill active ffmpeg child immediately so any blocked stdout read returns EOF at once.
            if let Some(child) = ctrl.video_child.as_mut() {
                let _ = child.kill();
            }
            cv.notify_all();
            audio
        };
        if let Some(mut audio) = audio_to_stop {
            audio.stop();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        // Final reap safeguard in case worker exited before taking any child process.
        let (video_leftover, audio_leftover) = {
            let (lock, _) = &*self.control;
            let mut ctrl = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (ctrl.video_child.take(), ctrl.audio_player.take())
        };
        if let Some(mut child) = video_leftover {
            kill_and_reap(&mut child);
        }
        if let Some(mut audio) = audio_leftover {
            audio.stop();
        }
    }
}

impl Drop for ActiveVideoPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

fn control_is_stopped(control: &(Mutex<LivePlaybackControl>, Condvar)) -> bool {
    control
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .stopped
}

fn run_video_playback_loop(
    meta: VideoMetadata,
    initial_start_secs: f64,
    control: Arc<(Mutex<LivePlaybackControl>, Condvar)>,
    slot: Arc<Mutex<VideoFrameSlot>>,
    looping: Arc<AtomicBool>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let target_fps = meta.fps.clamp(1.0, MAX_VIDEO_PLAYBACK_FPS);
    let frame_period = Duration::from_secs_f64(1.0 / target_fps);
    let Some(frame_bytes) = RgbaFrame::expected_len(meta.render_width, meta.render_height) else {
        let (video, audio, _) = {
            let (lock, _) = &*control;
            let mut ctrl = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ctrl.worker_mark_exited()
        };
        if let Some(mut c) = video {
            kill_and_reap(&mut c);
        }
        if let Some(mut a) = audio {
            a.stop();
        }
        return;
    };

    let mut current_start = initial_start_secs.max(0.0);

    loop {
        let (should_stop, should_spawn_audio, stale_audio) = {
            let (lock, _) = &*control;
            let mut ctrl = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ctrl.worker_begin_audio_check(meta.has_audio)
        };
        if let Some(mut old) = stale_audio {
            old.stop();
        }
        if should_stop {
            break;
        }

        // Start audio outside lock, then atomically re-check `stopped` and `muted` under lock.
        let audio_active = if should_spawn_audio {
            let player = AudioPlayer::spawn(&meta.local_path, current_start);
            let install = {
                let (lock, _) = &*control;
                let mut ctrl = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                ctrl.worker_install_audio(player)
            };
            match install {
                playback_fsm::WorkerAudioInstall::AbortStopped { discard } => {
                    if let Some(mut p) = discard {
                        p.stop();
                    }
                    break;
                }
                playback_fsm::WorkerAudioInstall::DiscardMuted { discard } => {
                    if let Some(mut p) = discard {
                        p.stop();
                    }
                    false
                }
                playback_fsm::WorkerAudioInstall::AlreadyPresent { discard } => {
                    if let Some(mut p) = discard {
                        p.stop();
                    }
                    true
                }
                playback_fsm::WorkerAudioInstall::Installed { active } => active,
            }
        } else {
            false
        };

        if let Ok(mut s) = slot.lock() {
            s.audio_active = audio_active;
            s.ended = false;
            s.state_dirty = true;
        }

        if control_is_stopped(&control) {
            break;
        }

        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
        if current_start > 0.001 {
            cmd.args(["-ss", &format!("{current_start:.3}")]);
        }
        cmd.arg("-i")
            .arg(&meta.local_path)
            .args([
                "-an",
                "-vf",
                &format!(
                    "scale={}:{}:flags=bilinear,fps={target_fps:.3}",
                    meta.render_width, meta.render_height
                ),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                warn!("failed to spawn ffmpeg playback process: {err}");
                break;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            kill_and_reap(&mut child);
            break;
        };

        // Atomically re-check `stopped` under `PlaybackControl` before storing `ffmpeg` child.
        let video_install = {
            let (lock, _) = &*control;
            let mut ctrl = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ctrl.worker_install_video(child)
        };
        match video_install {
            playback_fsm::WorkerVideoInstall::AbortStopped {
                mut discard_video,
                discard_audio,
            } => {
                drop(stdout);
                kill_and_reap(&mut discard_video);
                if let Some(mut a) = discard_audio {
                    a.stop();
                }
                break;
            }
            playback_fsm::WorkerVideoInstall::Installed { replaced_video } => {
                if let Some(mut old) = replaced_video {
                    kill_and_reap(&mut old);
                }
            }
        }

        let mut frame_index: u64 = 0;
        let mut wall_start: Option<Instant> = None;
        let mut eof_reached = false;

        loop {
            if control_is_stopped(&control) {
                break;
            }

            let mut buf = vec![0u8; frame_bytes];
            match stdout.read_exact(&mut buf) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                    eof_reached = true;
                    break;
                }
                Err(_) => {
                    break;
                }
            }

            if control_is_stopped(&control) {
                break;
            }

            let now = Instant::now();
            let origin = *wall_start.get_or_insert(now);
            let pts_offset = Duration::from_secs_f64(frame_index as f64 / target_fps);
            let target_time = origin + pts_offset;

            if target_time > now {
                let wait_dur = target_time.saturating_duration_since(now);
                let (lock, cv) = &*control;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (guard, _) = cv
                    .wait_timeout_while(guard, wait_dur, |c| !c.stopped)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if guard.stopped {
                    break;
                }
            }

            let mut pos = current_start + (frame_index as f64 / target_fps);
            if meta.duration_secs > 0.0 {
                pos = pos.min(meta.duration_secs);
            }

            // Refresh audio active flag without blocking.
            let audio_still_running = {
                let (lock, _) = &*control;
                let mut ctrl = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                ctrl.audio_player
                    .as_mut()
                    .is_some_and(AudioPlayer::is_running)
            };

            let next_due = origin + Duration::from_secs_f64((frame_index + 1) as f64 / target_fps);
            if let Ok(mut s) = slot.lock() {
                s.latest_frame = Some((
                    RgbaFrame {
                        width: meta.render_width,
                        height: meta.render_height,
                        rgba: buf,
                    },
                    pos,
                ));
                s.position_secs = pos;
                s.next_frame_due = Some(next_due.max(Instant::now() + frame_period / 4));
                s.audio_active = audio_still_running;
            }

            if let Some(ref wake) = waker {
                wake();
            }

            frame_index = frame_index.saturating_add(1);
        }

        // Always close stdout and reap ffmpeg/audio before looping or exiting.
        drop(stdout);
        let (child_to_reap, audio_to_stop, was_stopped) = {
            let (lock, _) = &*control;
            let mut ctrl = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                ctrl.video_child.take(),
                ctrl.audio_player.take(),
                ctrl.stopped,
            )
        };
        if let Some(mut c) = child_to_reap {
            kill_and_reap(&mut c);
        }
        if let Some(mut a) = audio_to_stop {
            a.stop();
        }

        if was_stopped {
            break;
        }

        if eof_reached && looping.load(Ordering::SeqCst) && frame_index > 0 {
            current_start = 0.0;
            continue;
        }

        break;
    }

    // Atomically mark `worker_exited = true` and reap any process that `set_muted(false)` may
    // have raced in right before exit, BEFORE publishing `slot.ended = true`.
    let (final_video, final_audio, was_stopped) = {
        let (lock, _) = &*control;
        let mut ctrl = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ctrl.worker_mark_exited()
    };
    if let Some(mut c) = final_video {
        kill_and_reap(&mut c);
    }
    if let Some(mut a) = final_audio {
        a.stop();
    }

    if !was_stopped {
        // Natural end-of-stream (or ffmpeg spawn failure while not stopped).
        if let Ok(mut s) = slot.lock() {
            s.ended = true;
            s.next_frame_due = None;
            s.audio_active = false;
            if meta.duration_secs > 0.0 {
                s.position_secs = meta.duration_secs;
            }
            s.state_dirty = true;
        }
        if let Some(ref wake) = waker {
            wake();
        }
    }
}

// ============================================================================
// F10: `notify` (`inotify`) Parent-Directory Watcher Coordinator
// ============================================================================

const FILE_WATCH_DEBOUNCE: Duration = Duration::from_millis(60);

struct WatchedTabEntry {
    watched_path: PathBuf,
    canonical_path: Option<PathBuf>,
    parent_dir: PathBuf,
    canonical_parent_dir: Option<PathBuf>,
    /// Parent directory that actually succeeded in `watcher.watch(...)` (so `unwatch_tab`
    /// never over-decrements another tab's refcount after a failed `watch()` call).
    watched_parent_dir: Option<PathBuf>,
    /// Canonical parent directory that actually succeeded in `watcher.watch(...)`.
    watched_canonical_parent_dir: Option<PathBuf>,
    file_name: std::ffi::OsString,
    canonical_file_name: Option<std::ffi::OsString>,
    display_path: String,
    kind: MediaKind,
    reload_deadline: Option<Instant>,
}

struct WatchSharedState {
    tabs: HashMap<ViewerTabId, WatchedTabEntry>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
}

struct ActiveWatcher {
    watcher: RecommendedWatcher,
    dir_refcounts: HashMap<PathBuf, NonZeroUsize>,
}

struct FileWatchCoordinator {
    watcher: Option<ActiveWatcher>,
    shared: Arc<Mutex<WatchSharedState>>,
}

impl FileWatchCoordinator {
    fn new(waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        let shared = Arc::new(Mutex::new(WatchSharedState {
            tabs: HashMap::new(),
            waker,
        }));
        let shared_cb = Arc::clone(&shared);
        let watcher = notify::recommended_watcher(move |res: notify::Result<NotifyEvent>| {
            let Ok(event) = res else {
                return;
            };
            if matches!(event.kind, EventKind::Access(_)) || event.paths.is_empty() {
                return;
            }
            let Ok(mut guard) = shared_cb.lock() else {
                return;
            };
            let now = Instant::now();
            let mut matched_any = false;
            for entry in guard.tabs.values_mut() {
                if event_matches_watched_tab(&event.paths, entry) {
                    entry.reload_deadline = Some(now + FILE_WATCH_DEBOUNCE);
                    matched_any = true;
                }
            }
            let waker = if matched_any {
                guard.waker.clone()
            } else {
                None
            };
            drop(guard);
            if let Some(wake) = waker {
                wake();
            }
        })
        .map_err(|e| warn!("failed to initialize notify watcher: {e}"))
        .ok()
        .map(|watcher| ActiveWatcher {
            watcher,
            dir_refcounts: HashMap::new(),
        });

        Self { watcher, shared }
    }

    fn set_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.waker = Some(waker);
        }
    }

    fn watch_tab(
        &mut self,
        tab_id: ViewerTabId,
        path: &Path,
        display_path: String,
        kind: MediaKind,
    ) {
        self.unwatch_tab(tab_id);

        let abs_path = absolutize_path(path);
        let Some(parent_dir) = abs_path.parent().map(Path::to_path_buf) else {
            return;
        };
        let Some(file_name) = abs_path.file_name().map(std::ffi::OsStr::to_os_string) else {
            return;
        };

        let canonical_path = fs::canonicalize(&abs_path).ok().filter(|c| c != &abs_path);
        let canonical_parent_dir = canonical_path
            .as_ref()
            .and_then(|c| c.parent())
            .map(Path::to_path_buf)
            .filter(|cp| cp != &parent_dir);
        let canonical_file_name = canonical_path
            .as_ref()
            .and_then(|c| c.file_name())
            .map(std::ffi::OsStr::to_os_string);

        let watched_parent_dir = self
            .acquire_dir_watch(&parent_dir)
            .then(|| parent_dir.clone());
        let watched_canonical_parent_dir = canonical_parent_dir
            .as_ref()
            .and_then(|cdir| self.acquire_dir_watch(cdir).then(|| cdir.clone()));

        if let Ok(mut guard) = self.shared.lock() {
            guard.tabs.insert(
                tab_id,
                WatchedTabEntry {
                    watched_path: abs_path,
                    canonical_path,
                    parent_dir,
                    canonical_parent_dir,
                    watched_parent_dir,
                    watched_canonical_parent_dir,
                    file_name,
                    canonical_file_name,
                    display_path,
                    kind,
                    reload_deadline: None,
                },
            );
        }
    }

    fn unwatch_tab(&mut self, tab_id: ViewerTabId) {
        let removed = self
            .shared
            .lock()
            .ok()
            .and_then(|mut guard| guard.tabs.remove(&tab_id));
        if let Some(entry) = removed {
            if let Some(ref pdir) = entry.watched_parent_dir {
                self.release_dir_watch(pdir);
            }
            if let Some(ref cdir) = entry.watched_canonical_parent_dir {
                self.release_dir_watch(cdir);
            }
        }
    }

    fn unwatch_all(&mut self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.tabs.clear();
        }
        if let Some(active) = self.watcher.as_mut() {
            let dirs: Vec<PathBuf> = active.dir_refcounts.keys().cloned().collect();
            for dir in dirs {
                let _ = active.watcher.unwatch(&dir);
            }
            active.dir_refcounts.clear();
        }
    }

    fn take_due_reloads(&self, now: Instant) -> Vec<(ViewerTabId, PathBuf, String, MediaKind)> {
        let Ok(mut guard) = self.shared.lock() else {
            return Vec::new();
        };
        let mut due = Vec::new();
        for (&tab_id, entry) in &mut guard.tabs {
            if let Some(deadline) = entry.reload_deadline
                && now >= deadline
            {
                entry.reload_deadline = None;
                due.push((
                    tab_id,
                    entry.watched_path.clone(),
                    entry.display_path.clone(),
                    entry.kind,
                ));
            }
        }
        due
    }

    fn earliest_deadline(&self) -> Option<Instant> {
        let Ok(guard) = self.shared.lock() else {
            return None;
        };
        guard.tabs.values().filter_map(|e| e.reload_deadline).min()
    }

    #[cfg(test)]
    fn watched_dir_count(&self) -> usize {
        self.watcher.as_ref().map_or(0, |a| a.dir_refcounts.len())
    }

    fn acquire_dir_watch(&mut self, dir: &Path) -> bool {
        let Some(active) = self.watcher.as_mut() else {
            return false;
        };
        if let Some(count) = active.dir_refcounts.get_mut(dir) {
            *count = count.saturating_add(1);
            return true;
        }
        match active.watcher.watch(dir, RecursiveMode::NonRecursive) {
            Ok(()) => {
                active
                    .dir_refcounts
                    .insert(dir.to_path_buf(), NonZeroUsize::MIN);
                true
            }
            Err(e) => {
                debug!("notify watch failed for {}: {e}", dir.display());
                false
            }
        }
    }

    fn release_dir_watch(&mut self, dir: &Path) {
        let Some(active) = self.watcher.as_mut() else {
            return;
        };
        let Some(count) = active.dir_refcounts.get_mut(dir) else {
            return;
        };
        if let Some(dec) = NonZeroUsize::new(count.get() - 1) {
            *count = dec;
        } else {
            active.dir_refcounts.remove(dir);
            let _ = active.watcher.unwatch(dir);
        }
    }
}

impl Drop for FileWatchCoordinator {
    fn drop(&mut self) {
        self.unwatch_all();
    }
}

fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

fn event_matches_watched_tab(paths: &[PathBuf], entry: &WatchedTabEntry) -> bool {
    paths.iter().any(|ev_path| {
        if ev_path == &entry.watched_path {
            return true;
        }
        if entry
            .canonical_path
            .as_ref()
            .is_some_and(|cp| ev_path == cp)
        {
            return true;
        }
        let Some(ev_name) = ev_path.file_name() else {
            return false;
        };
        if ev_name == entry.file_name
            && ev_path.parent().is_some_and(|p| {
                p == entry.parent_dir
                    || fs::canonicalize(p).ok().as_ref() == Some(&entry.parent_dir)
            })
        {
            return true;
        }
        entry
            .canonical_file_name
            .as_ref()
            .zip(entry.canonical_parent_dir.as_ref())
            .is_some_and(|(cn, cd)| {
                ev_name == cn.as_os_str() && ev_path.parent().is_some_and(|p| p == cd)
            })
    })
}

// ============================================================================
// F11: Git Status & Unified Diff Parser
// ============================================================================

/// Computes repository status and unified diff hunks for `path`.
/// Returns `None` if `path` is not inside a git worktree or is clean/unmodified.
pub fn compute_git_diff(path: &Path) -> Option<GitFileDiff> {
    let probe_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let top_out = Command::new("git")
        .arg("-C")
        .arg(probe_dir)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !top_out.status.success() {
        return None;
    }
    let toplevel_str = String::from_utf8_lossy(&top_out.stdout).trim().to_owned();
    if toplevel_str.is_empty() {
        return None;
    }
    let toplevel = fs::canonicalize(&toplevel_str).unwrap_or_else(|_| PathBuf::from(&toplevel_str));
    let abs_file = fs::canonicalize(path).unwrap_or_else(|_| absolutize_path(path));
    let rel_path = abs_file.strip_prefix(&toplevel).ok()?.to_path_buf();

    let status_out = Command::new("git")
        .arg("-C")
        .arg(&toplevel)
        .args(["status", "--porcelain=v1", "--"])
        .arg(&rel_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !status_out.status.success() {
        return None;
    }
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    let first_line = status_text.lines().find(|l| !l.trim().is_empty())?;
    let bytes = first_line.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let x = bytes[0] as char;
    let y = bytes[1] as char;
    if x == '?' && y == '?' {
        return Some(GitFileDiff {
            is_untracked: true,
            ..GitFileDiff::default()
        });
    }
    if x == '!' && y == '!' {
        return None;
    }

    let has_staged = matches!(x, 'M' | 'A' | 'D' | 'R' | 'C');
    let has_unstaged = matches!(y, 'M' | 'D' | 'A' | 'R' | 'C');

    let mut diff_out = Command::new("git")
        .arg("-C")
        .arg(&toplevel)
        .args(["diff", "HEAD", "-U3", "--no-color", "--"])
        .arg(&rel_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !diff_out.status.success() {
        // Fresh repo with no commits yet (`HEAD` unresolved): fall back to `--cached`.
        diff_out = Command::new("git")
            .arg("-C")
            .arg(&toplevel)
            .args(["diff", "--cached", "-U3", "--no-color", "--"])
            .arg(&rel_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
    }

    let diff_text = String::from_utf8_lossy(&diff_out.stdout);
    let mut parsed = parse_unified_git_diff(&diff_text, has_staged, has_unstaged);

    // If both staged and unstaged changes exist, tag staged-only working lines distinctly
    // from unstaged lines when an unstaged diff doesn't touch them.
    if has_staged
        && has_unstaged
        && let Ok(unstaged_out) = Command::new("git")
            .arg("-C")
            .arg(&toplevel)
            .args(["diff", "-U0", "--no-color", "--"])
            .arg(&rel_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        && unstaged_out.status.success()
    {
        let unstaged_text = String::from_utf8_lossy(&unstaged_out.stdout);
        let unstaged_diff = parse_unified_git_diff(&unstaged_text, false, true);
        for (&line_no, mark) in &mut parsed.line_marks {
            if !unstaged_diff.line_marks.contains_key(&line_no) {
                *mark = match *mark {
                    DiffGutterKind::UnstagedAdded => DiffGutterKind::StagedAdded,
                    DiffGutterKind::UnstagedModified => DiffGutterKind::StagedModified,
                    other => other,
                };
            }
        }
    }

    Some(parsed)
}

fn parse_unified_git_diff(diff_text: &str, has_staged: bool, has_unstaged: bool) -> GitFileDiff {
    let mut result = GitFileDiff {
        has_staged,
        has_unstaged,
        is_untracked: false,
        added_count: 0,
        removed_count: 0,
        line_marks: HashMap::new(),
        deleted_after_lines: HashSet::new(),
        hunks: Vec::new(),
    };

    let mut current_hunk: Option<GitDiffHunk> = None;
    let mut old_cur = 1usize;
    let mut new_cur = 1usize;
    let mut pending_minus_in_block = 0usize;
    let mut last_new_before_block = 0usize;
    let staged_only = has_staged && !has_unstaged;

    let flush_block =
        |pending_minus: &mut usize, last_new_before: usize, result: &mut GitFileDiff| {
            if *pending_minus > 0 {
                result.deleted_after_lines.insert(last_new_before);
                *pending_minus = 0;
            }
        };

    for raw_line in diff_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((old_start, old_count, new_start, new_count)) = parse_hunk_header(line) {
            flush_block(
                &mut pending_minus_in_block,
                last_new_before_block,
                &mut result,
            );
            if let Some(h) = current_hunk.take() {
                result.hunks.push(h);
            }
            old_cur = old_start;
            new_cur = new_start;
            last_new_before_block = new_start.saturating_sub(1);
            current_hunk = Some(GitDiffHunk {
                header: line.to_owned(),
                old_start,
                old_count,
                new_start,
                new_count,
                lines: Vec::new(),
            });
            continue;
        }

        let Some(hunk) = current_hunk.as_mut() else {
            continue;
        };

        if let Some(rest) = line.strip_prefix('+') {
            let kind = if pending_minus_in_block > 0 {
                pending_minus_in_block -= 1;
                if staged_only {
                    DiffGutterKind::StagedModified
                } else {
                    DiffGutterKind::UnstagedModified
                }
            } else if staged_only {
                DiffGutterKind::StagedAdded
            } else {
                DiffGutterKind::UnstagedAdded
            };
            result.line_marks.insert(new_cur, kind);
            result.added_count += 1;
            hunk.lines.push(GitDiffLine {
                old_line: None,
                new_line: Some(new_cur),
                kind: DiffLineKind::Added,
                text: rest.to_owned(),
            });
            last_new_before_block = new_cur;
            new_cur += 1;
        } else if let Some(rest) = line.strip_prefix('-') {
            if pending_minus_in_block == 0 {
                last_new_before_block = new_cur.saturating_sub(1);
            }
            pending_minus_in_block += 1;
            result.removed_count += 1;
            hunk.lines.push(GitDiffLine {
                old_line: Some(old_cur),
                new_line: None,
                kind: DiffLineKind::Removed,
                text: rest.to_owned(),
            });
            old_cur += 1;
        } else if let Some(rest) = line.strip_prefix(' ') {
            flush_block(
                &mut pending_minus_in_block,
                last_new_before_block,
                &mut result,
            );
            hunk.lines.push(GitDiffLine {
                old_line: Some(old_cur),
                new_line: Some(new_cur),
                kind: DiffLineKind::Context,
                text: rest.to_owned(),
            });
            last_new_before_block = new_cur;
            old_cur += 1;
            new_cur += 1;
        }
    }

    flush_block(
        &mut pending_minus_in_block,
        last_new_before_block,
        &mut result,
    );
    if let Some(h) = current_hunk.take() {
        result.hunks.push(h);
    }

    result
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let range_part = &rest[..end];
    let (old_part, new_part) = range_part.split_once(" +")?;
    let parse_range = |s: &str| -> Option<(usize, usize)> {
        if let Some((start_s, count_s)) = s.split_once(',') {
            Some((start_s.parse().ok()?, count_s.parse().ok()?))
        } else {
            Some((s.parse().ok()?, 1))
        }
    };
    let (old_start, old_count) = parse_range(old_part)?;
    let (new_start, new_count) = parse_range(new_part)?;
    Some((old_start, old_count, new_start, new_count))
}

// ============================================================================
// F13: Inline Markdown Image Extraction
// ============================================================================

const MAX_INLINE_MD_IMAGES: usize = 16;

fn is_markdown_path(path: &Path, display_path: &str) -> bool {
    let ext = path
        .extension()
        .or_else(|| Path::new(display_path).extension())
        .and_then(|e| e.to_str());
    matches!(
        ext.map(str::to_ascii_lowercase).as_deref(),
        Some("md" | "markdown")
    )
}

fn extract_inline_markdown_images(local_path: &Path, lines: &[String]) -> Vec<InlineMarkdownImage> {
    let base_dir = local_path.parent().unwrap_or_else(|| Path::new("."));
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut active_fence: Option<(char, usize)> = None;

    for line in lines {
        let trimmed = line.trim_start();
        if let Some((f_char, f_len)) = active_fence {
            if ui_chrome::is_closing_markdown_fence(trimmed, f_char, f_len) {
                active_fence = None;
            }
            continue;
        }
        if let Some((f_char, f_len, _)) = ui_chrome::parse_markdown_fence(trimmed) {
            active_fence = Some((f_char, f_len));
            continue;
        }

        for (_alt, cleaned) in ui_chrome::extract_markdown_image_refs(line) {
            if cleaned.is_empty()
                || cleaned.starts_with("http://")
                || cleaned.starts_with("https://")
                || cleaned.starts_with("data:")
                || !seen.insert(cleaned.clone())
            {
                continue;
            }

            let candidate = Path::new(&cleaned);
            let resolved = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                base_dir.join(candidate)
            };

            if let Ok(decoded) = decode_image_file(&resolved)
                && let Some(first) = decoded.frames.into_iter().next()
            {
                let frame = first.frame;
                out.push(InlineMarkdownImage {
                    src: cleaned,
                    width: frame.width,
                    height: frame.height,
                    frame,
                });
                if out.len() >= MAX_INLINE_MD_IMAGES {
                    return out;
                }
            }
        }
    }

    out
}

// ============================================================================
// F14: Audio Metadata, 96-Bar Waveform Extraction & Playback
// ============================================================================

const AUDIO_WAVEFORM_BARS: usize = 96;
const AUDIO_PLAYBACK_WAKEUP_INTERVAL: Duration = Duration::from_millis(33);

/// Probes audio stream metadata via `ffprobe` and extracts 96 normalized RMS waveform peaks.
pub fn probe_audio_metadata_and_peaks(
    path: &Path,
    display_path: Option<&str>,
) -> Result<AudioMetadata, String> {
    let meta = fs::metadata(path).map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let file_size_bytes = meta.len();
    if file_size_bytes == 0 {
        return Err(format!("empty audio file (0 bytes): {}", path.display()));
    }

    let output = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run ffprobe: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "ffprobe failed for audio ({}): {}",
            output.status,
            stderr.trim()
        ));
    }

    let parsed: FfprobeOutput = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("failed to parse audio ffprobe JSON: {e}"))?;

    let audio_stream = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"))
        .ok_or_else(|| "no audio stream found in file".to_owned())?;

    let codec = audio_stream
        .codec_name
        .clone()
        .unwrap_or_else(|| "unknown".to_owned());
    let sample_rate_hz = audio_stream
        .sample_rate
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok());
    let channels = audio_stream.channels;
    let bitrate_kbps = audio_stream
        .bit_rate
        .as_deref()
        .or_else(|| parsed.format.as_ref().and_then(|f| f.bit_rate.as_deref()))
        .and_then(|s| s.parse::<u64>().ok())
        .map(|bps| (bps / 1000) as u32)
        .filter(|&k| k > 0);
    let duration_secs = parsed
        .format
        .as_ref()
        .and_then(|f| f.duration.as_deref())
        .or(audio_stream.duration.as_deref())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|d| d.is_finite() && *d >= 0.0)
        .unwrap_or(0.0);

    let (waveform_peaks, warning_banner) =
        match extract_audio_waveform_peaks(path, AUDIO_WAVEFORM_BARS) {
            Ok(peaks) => (peaks, None),
            Err(err) => (vec![0.0; AUDIO_WAVEFORM_BARS], Some(err)),
        };

    Ok(AudioMetadata {
        display_path: display_path
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| path.display().to_string()),
        local_path: path.to_path_buf(),
        duration_secs,
        codec,
        sample_rate_hz,
        channels,
        bitrate_kbps,
        file_size_bytes,
        waveform_peaks,
        warning_banner,
    })
}

fn extract_audio_waveform_peaks(path: &Path, bar_count: usize) -> Result<Vec<f32>, String> {
    if bar_count == 0 {
        return Ok(Vec::new());
    }
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args(["-vn", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to spawn ffmpeg for waveform: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("waveform extraction failed: {}", stderr.trim()));
    }

    let sample_count = output.stdout.len() / 2;
    if sample_count == 0 {
        return Ok(vec![0.0; bar_count]);
    }

    let mut raw_peaks = Vec::with_capacity(bar_count);
    let mut max_val = 0.0f32;
    for bar in 0..bar_count {
        let start = (bar * sample_count) / bar_count;
        let end = (((bar + 1) * sample_count) / bar_count)
            .max(start + 1)
            .min(sample_count);
        let mut sum_sq = 0.0f64;
        for idx in start..end {
            let b0 = output.stdout[idx * 2];
            let b1 = output.stdout[idx * 2 + 1];
            let s = i16::from_le_bytes([b0, b1]) as f64 / 32768.0;
            sum_sq += s * s;
        }
        let rms = (sum_sq / (end - start) as f64).sqrt() as f32;
        max_val = max_val.max(rms);
        raw_peaks.push(rms);
    }

    if max_val > 1e-5 {
        for p in &mut raw_peaks {
            *p = (*p / max_val).clamp(0.0, 1.0);
        }
    }
    Ok(raw_peaks)
}

struct ActiveAudioPlayback {
    player: Option<AudioPlayer>,
    started_at: Instant,
    start_secs: f64,
    last_reported_pos: f64,
}

impl ActiveAudioPlayback {
    fn start(path: &Path, start_secs: f64, muted: bool) -> Self {
        let player = if muted {
            None
        } else {
            AudioPlayer::spawn(path, start_secs)
        };
        Self {
            player,
            started_at: Instant::now(),
            start_secs,
            last_reported_pos: start_secs,
        }
    }

    fn current_position(&self) -> f64 {
        self.start_secs + self.started_at.elapsed().as_secs_f64()
    }

    fn is_player_running(&mut self) -> bool {
        self.player.as_mut().is_some_and(AudioPlayer::is_running)
    }

    fn stop(&mut self) {
        if let Some(mut p) = self.player.take() {
            p.stop();
        }
    }
}

impl Drop for ActiveAudioPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Explicit playback transport FSM for an audio tab.
enum AudioTransport {
    Paused { position_secs: f64 },
    Playing(ActiveAudioPlayback),
    Ended,
}

struct AudioTabState {
    metadata: AudioMetadata,
    muted: bool,
    looping: bool,
    transport: AudioTransport,
}

impl AudioTabState {
    fn new(metadata: AudioMetadata) -> Self {
        Self {
            metadata,
            muted: false,
            looping: false,
            transport: AudioTransport::Paused { position_secs: 0.0 },
        }
    }

    fn is_playing(&self) -> bool {
        matches!(self.transport, AudioTransport::Playing(_))
    }

    fn clamp_pos(&self, pos: f64) -> f64 {
        let finite = if pos.is_finite() { pos } else { 0.0 };
        if self.metadata.duration_secs > 0.0 {
            finite.clamp(0.0, self.metadata.duration_secs)
        } else {
            finite.max(0.0)
        }
    }

    fn snapshot(&self) -> AudioPlaybackState {
        let (playing, position_secs) = match &self.transport {
            AudioTransport::Paused { position_secs } => (false, *position_secs),
            AudioTransport::Playing(active) => (true, self.clamp_pos(active.current_position())),
            AudioTransport::Ended => (false, self.metadata.duration_secs),
        };
        AudioPlaybackState {
            playing,
            position_secs,
            muted: self.muted,
            looping: self.looping,
        }
    }

    fn stop_playback(&mut self) {
        let prev = std::mem::replace(
            &mut self.transport,
            AudioTransport::Paused { position_secs: 0.0 },
        );
        self.transport = match prev {
            AudioTransport::Playing(mut active) => {
                let pos = self.clamp_pos(active.current_position());
                active.stop();
                AudioTransport::Paused { position_secs: pos }
            }
            other => other,
        };
    }

    fn tick(&mut self) -> bool {
        let dur = self.metadata.duration_secs;
        let (reached_end, position_changed) = match &mut self.transport {
            AudioTransport::Playing(active) => {
                let elapsed_pos = active.current_position();
                let ended = if dur > 0.0 {
                    elapsed_pos >= dur
                } else {
                    // When container metadata reports `duration_secs == 0.0`, avoid playing
                    // infinitely by checking whether the underlying audio backend is still alive.
                    !active.is_player_running()
                };
                if ended {
                    (true, true)
                } else {
                    let clamped = if dur > 0.0 {
                        elapsed_pos.clamp(0.0, dur)
                    } else {
                        elapsed_pos.max(0.0)
                    };
                    let moved = (clamped - active.last_reported_pos).abs() > 1e-4;
                    if moved {
                        active.last_reported_pos = clamped;
                    }
                    (false, moved)
                }
            }
            AudioTransport::Paused { .. } | AudioTransport::Ended => return false,
        };

        if reached_end {
            self.stop_playback();
            if self.looping && (dur > 0.0 || !self.muted) {
                let restarted =
                    ActiveAudioPlayback::start(&self.metadata.local_path, 0.0, self.muted);
                if dur > 0.0 || restarted.player.is_some() {
                    self.transport = AudioTransport::Playing(restarted);
                } else {
                    self.transport = AudioTransport::Ended;
                }
            } else {
                self.transport = AudioTransport::Ended;
            }
            return true;
        }

        position_changed
    }
}

impl Drop for AudioTabState {
    fn drop(&mut self) {
        self.stop_playback();
    }
}

// ============================================================================
// F14: PDF Probing, Page Rasterization (`pdftoppm`), and Text Fallback (`pdftotext`)
// ============================================================================

/// Validates `%PDF-` header, probes page count via `pdfinfo`, rasterizes `target_page`
/// via `pdftoppm`, and extracts page text via `pdftotext`.
pub fn load_pdf_document_page(
    path: &Path,
    display_path: Option<&str>,
    target_page: usize,
) -> Result<(PdfMetadata, Option<RgbaFrame>), String> {
    let meta = fs::metadata(path).map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    let file_size_bytes = meta.len();
    if file_size_bytes == 0 {
        return Err(format!("empty PDF file (0 bytes): {}", path.display()));
    }

    let mut head = [0u8; 1024];
    let n = File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if !head[..n].windows(5).any(|w| w == b"%PDF-") {
        return Err(format!(
            "invalid PDF file (missing %PDF- header): {}",
            path.display()
        ));
    }

    let page_count = probe_pdf_page_count(path)?;
    let clamped_page = target_page.clamp(1, page_count.max(1));
    let page_text = extract_pdf_page_text(path, clamped_page);

    match rasterize_pdf_page_png(path, clamped_page) {
        Ok(frame) => {
            let metadata = PdfMetadata {
                display_path: display_path
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| path.display().to_string()),
                local_path: path.to_path_buf(),
                page_count,
                current_page: clamped_page,
                page_width: frame.width,
                page_height: frame.height,
                file_size_bytes,
                page_text,
                fallback_notice: None,
            };
            Ok((metadata, Some(frame)))
        }
        Err(render_err) => {
            if let Some(text) = page_text.as_ref().filter(|t| !t.trim().is_empty()) {
                let _ = text;
                let metadata = PdfMetadata {
                    display_path: display_path
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| path.display().to_string()),
                    local_path: path.to_path_buf(),
                    page_count,
                    current_page: clamped_page,
                    page_width: 0,
                    page_height: 0,
                    file_size_bytes,
                    page_text,
                    fallback_notice: Some(format!(
                        "PDF page rasterization unavailable ({render_err}); showing extracted text."
                    )),
                };
                Ok((metadata, None))
            } else {
                Err(format!(
                    "failed to render PDF page {clamped_page}: {render_err}"
                ))
            }
        }
    }
}

fn probe_pdf_page_count(path: &Path) -> Result<usize, String> {
    let output = Command::new("pdfinfo")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run pdfinfo: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("pdfinfo failed: {}", stderr.trim()));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Pages:")
            && let Ok(pages) = rest.trim().parse::<usize>()
        {
            return Ok(pages.max(1));
        }
    }
    Err("pdfinfo output did not contain page count".to_owned())
}

fn rasterize_pdf_page_png(path: &Path, page: usize) -> Result<RgbaFrame, String> {
    let page_str = page.to_string();
    let output = Command::new("pdftoppm")
        .args([
            "-png",
            "-r",
            "144",
            "-f",
            &page_str,
            "-l",
            &page_str,
            "-singlefile",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run pdftoppm: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("pdftoppm failed: {}", stderr.trim()));
    }
    if output.stdout.is_empty() {
        return Err("pdftoppm produced empty PNG output".to_owned());
    }

    let img = image::load_from_memory_with_format(&output.stdout, ImageFormat::Png)
        .map_err(|e| format!("failed to decode pdftoppm PNG: {e}"))?;
    Ok(dynamic_image_to_rgba_frame(img))
}

fn extract_pdf_page_text(path: &Path, page: usize) -> Option<String> {
    let page_str = page.to_string();
    let output = Command::new("pdftotext")
        .args(["-f", &page_str, "-l", &page_str, "-layout"])
        .arg(path)
        .arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

struct PdfTabState {
    display_path: String,
    local_path: PathBuf,
    page_count: usize,
    current_page: usize,
    page_req_seq: u64,
}

// ============================================================================
// Internal Backend State & Worker Messages
// ============================================================================

enum WorkerResult {
    Text {
        tab_id: ViewerTabId,
        epoch: u64,
        content: TextContent,
        is_reload: bool,
    },
    Image {
        tab_id: ViewerTabId,
        epoch: u64,
        decoded: DecodedImage,
    },
    Video {
        tab_id: ViewerTabId,
        epoch: u64,
        metadata: VideoMetadata,
        poster_frame: Option<RgbaFrame>,
    },
    VideoSeekFrame {
        tab_id: ViewerTabId,
        epoch: u64,
        seek_seq: u64,
        position_secs: f64,
        frame: RgbaFrame,
    },
    Audio {
        tab_id: ViewerTabId,
        epoch: u64,
        metadata: AudioMetadata,
    },
    Pdf {
        tab_id: ViewerTabId,
        epoch: u64,
        metadata: PdfMetadata,
        page_frame: Option<RgbaFrame>,
    },
    PdfPageRendered {
        tab_id: ViewerTabId,
        epoch: u64,
        page_req_seq: u64,
        metadata: PdfMetadata,
        page_frame: Option<RgbaFrame>,
    },
    Error {
        tab_id: ViewerTabId,
        epoch: u64,
        page_req_seq: Option<u64>,
        error: String,
        is_reload: bool,
    },
}

struct AnimatedImageState {
    frames: Vec<AnimatedFrame>,
    current_index: usize,
    next_frame_at: Instant,
}

/// Explicit playback transport FSM for a video tab.
enum VideoTransport {
    Paused {
        position_secs: f64,
        seek_seq: u64,
    },
    Playing {
        active: ActiveVideoPlayback,
        position_secs: f64,
        audio_active: bool,
    },
    Ended,
}

struct VideoTabState {
    metadata: VideoMetadata,
    muted: bool,
    looping: bool,
    next_seek_seq: u64,
    transport: VideoTransport,
}

impl VideoTabState {
    fn new(metadata: VideoMetadata) -> Self {
        Self {
            metadata,
            muted: false,
            looping: false,
            next_seek_seq: 0,
            transport: VideoTransport::Paused {
                position_secs: 0.0,
                seek_seq: 0,
            },
        }
    }

    fn is_playing(&self) -> bool {
        matches!(self.transport, VideoTransport::Playing { .. })
    }

    fn bump_seek_seq(&mut self) -> u64 {
        self.next_seek_seq = self.next_seek_seq.saturating_add(1);
        self.next_seek_seq
    }

    fn clamp_pos(&self, pos: f64) -> f64 {
        let finite = if pos.is_finite() { pos } else { 0.0 };
        if self.metadata.duration_secs > 0.0 {
            finite.clamp(0.0, self.metadata.duration_secs)
        } else {
            finite.max(0.0)
        }
    }

    fn snapshot(&self) -> VideoPlaybackState {
        let (playing, position_secs) = match &self.transport {
            VideoTransport::Paused { position_secs, .. } => (false, *position_secs),
            VideoTransport::Playing { position_secs, .. } => (true, *position_secs),
            VideoTransport::Ended => (false, self.metadata.duration_secs),
        };
        VideoPlaybackState {
            playing,
            position_secs,
            muted: self.muted,
            looping: self.looping,
        }
    }

    fn stop_playback(&mut self) {
        let prev = std::mem::replace(&mut self.transport, VideoTransport::Ended);
        self.transport = match prev {
            VideoTransport::Playing {
                mut active,
                position_secs,
                ..
            } => {
                let pos = active
                    .slot
                    .lock()
                    .map(|s| s.position_secs)
                    .unwrap_or(position_secs);
                active.stop();
                let seek_seq = self.bump_seek_seq();
                VideoTransport::Paused {
                    position_secs: pos,
                    seek_seq,
                }
            }
            other => other,
        };
    }
}

impl Drop for VideoTabState {
    fn drop(&mut self) {
        self.stop_playback();
    }
}

/// Explicit mutually-exclusive media state for an open viewer tab.
enum TabMedia {
    Loading,
    Text,
    StaticImage,
    AnimatedImage(AnimatedImageState),
    Video(VideoTabState),
    Audio(AudioTabState),
    Pdf(PdfTabState),
}

struct TabEntry {
    epoch: u64,
    generation: u64,
    media: TabMedia,
}

impl TabEntry {
    fn new(epoch: u64) -> Self {
        Self {
            epoch,
            generation: 0,
            media: TabMedia::Loading,
        }
    }

    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.generation
    }

    fn stop_media(&mut self) {
        let prev = std::mem::replace(&mut self.media, TabMedia::Loading);
        match prev {
            TabMedia::Video(mut v) => v.stop_playback(),
            TabMedia::Audio(mut a) => a.stop_playback(),
            TabMedia::Loading
            | TabMedia::Text
            | TabMedia::StaticImage
            | TabMedia::AnimatedImage(_)
            | TabMedia::Pdf(_) => {}
        }
    }

    fn video(&self) -> Option<&VideoTabState> {
        match &self.media {
            TabMedia::Video(v) => Some(v),
            _ => None,
        }
    }

    fn video_mut(&mut self) -> Option<&mut VideoTabState> {
        match &mut self.media {
            TabMedia::Video(v) => Some(v),
            _ => None,
        }
    }

    fn audio(&self) -> Option<&AudioTabState> {
        match &self.media {
            TabMedia::Audio(a) => Some(a),
            _ => None,
        }
    }

    fn audio_mut(&mut self) -> Option<&mut AudioTabState> {
        match &mut self.media {
            TabMedia::Audio(a) => Some(a),
            _ => None,
        }
    }

    fn pdf_mut(&mut self) -> Option<&mut PdfTabState> {
        match &mut self.media {
            TabMedia::Pdf(p) => Some(p),
            _ => None,
        }
    }
}

// ============================================================================
// Public Non-Blocking Backend Manager (`MediaViewerBackend`)
// ============================================================================

/// Non-blocking async media backend driven from the main `winit` event loop.
pub struct MediaViewerBackend {
    tabs: HashMap<ViewerTabId, TabEntry>,
    tx: Sender<WorkerResult>,
    rx: Receiver<WorkerResult>,
    pending_events: Vec<MediaEvent>,
    pending_loads: Arc<AtomicU64>,
    epoch_counter: u64,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    watcher: FileWatchCoordinator,
}

impl Default for MediaViewerBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaViewerBackend {
    /// Creates a new backend with no external waker.
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tabs: HashMap::new(),
            tx,
            rx,
            pending_events: Vec::new(),
            pending_loads: Arc::new(AtomicU64::new(0)),
            epoch_counter: 0,
            waker: None,
            watcher: FileWatchCoordinator::new(None),
        }
    }

    /// Installs or replaces the wakeup callback for async completions and video frames.
    pub fn set_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        self.watcher.set_waker(Arc::clone(&waker));
        self.waker = Some(waker);
    }

    /// Starts an async background load of a local file for `tab_id`.
    pub fn request_load_local(
        &mut self,
        tab_id: ViewerTabId,
        path: impl Into<PathBuf>,
        kind: MediaKind,
    ) {
        self.request_load_local_at(tab_id, path, kind, None);
    }

    /// Starts an async background load of a local file for `tab_id`, optionally requesting
    /// an initial 1-based page for PDF documents (`sample.pdf:2`).
    pub fn request_load_local_at(
        &mut self,
        tab_id: ViewerTabId,
        path: impl Into<PathBuf>,
        kind: MediaKind,
        initial_page: Option<usize>,
    ) {
        let local_path = path.into();
        let display_path = local_path.display().to_string();
        let resolved_kind = kind.resolve(&local_path);
        if matches!(resolved_kind, MediaKind::Text | MediaKind::Auto) {
            self.watcher
                .watch_tab(tab_id, &local_path, display_path.clone(), kind);
        } else {
            self.watcher.unwatch_tab(tab_id);
        }
        self.spawn_load_task(
            tab_id,
            display_path,
            local_path,
            kind,
            initial_page.unwrap_or(1).max(1),
            false,
        );
    }

    /// Starts an async background load of a remote file already downloaded into `local_cached_path`
    /// (e.g. via Rex's `HostCommand::DownloadFile`), preserving `remote_path` as the display path.
    pub fn ingest_remote_file(
        &mut self,
        tab_id: ViewerTabId,
        remote_path: impl Into<String>,
        local_cached_path: impl Into<PathBuf>,
        kind: MediaKind,
    ) {
        self.watcher.unwatch_tab(tab_id);
        self.spawn_load_task(
            tab_id,
            remote_path.into(),
            local_cached_path.into(),
            kind,
            1,
            false,
        );
    }

    /// Drains all completed background loads, newly due animated image frames, debounced
    /// `inotify` reloads, audio playhead updates, and newly decoded video frames without blocking.
    pub fn poll_events(&mut self) -> Vec<MediaEvent> {
        let mut out = std::mem::take(&mut self.pending_events);
        let now = Instant::now();

        // 0. Trigger any debounced live auto-reloads from `notify` parent-dir watches.
        for (tab_id, path, display_path, kind) in self.watcher.take_due_reloads(now) {
            if self.tabs.contains_key(&tab_id) {
                self.spawn_load_task(tab_id, display_path, path, kind, 1, true);
            }
        }

        // 1. Drain completed background worker jobs.
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerResult::Text {
                    tab_id,
                    epoch,
                    content,
                    is_reload,
                } => {
                    if let Some(entry) = self.tab_mut_if_epoch(tab_id, epoch) {
                        entry.media = TabMedia::Text;
                        out.push(MediaEvent::TextLoaded {
                            tab_id,
                            content,
                            is_reload,
                        });
                    }
                }
                WorkerResult::Image {
                    tab_id,
                    epoch,
                    decoded,
                } => {
                    if let Some(entry) = self.tab_mut_if_epoch(tab_id, epoch) {
                        let initial_frame = if decoded.frames.len() > 1 {
                            let first = decoded.frames[0].frame.clone();
                            let first_delay = decoded.frames[0].delay;
                            entry.media = TabMedia::AnimatedImage(AnimatedImageState {
                                frames: decoded.frames,
                                current_index: 0,
                                next_frame_at: now + first_delay,
                            });
                            Some(first)
                        } else {
                            entry.media = TabMedia::StaticImage;
                            decoded.frames.into_iter().next().map(|f| f.frame)
                        };

                        if let Some(frame) = initial_frame {
                            let generation = entry.next_generation();
                            out.push(MediaEvent::ImageLoaded {
                                tab_id,
                                texture_key: texture_key_for_tab(tab_id),
                                generation,
                                metadata: decoded.metadata,
                                frame,
                            });
                        }
                    }
                }
                WorkerResult::Video {
                    tab_id,
                    epoch,
                    metadata,
                    poster_frame,
                } => {
                    if let Some(entry) = self.tab_mut_if_epoch(tab_id, epoch) {
                        let generation = if poster_frame.is_some() {
                            entry.next_generation()
                        } else {
                            entry.generation
                        };
                        let video_state = VideoTabState::new(metadata.clone());
                        let state = video_state.snapshot();
                        entry.media = TabMedia::Video(video_state);

                        out.push(MediaEvent::VideoLoaded {
                            tab_id,
                            texture_key: texture_key_for_tab(tab_id),
                            generation,
                            metadata,
                            poster_frame,
                            state,
                        });
                    }
                }
                WorkerResult::VideoSeekFrame {
                    tab_id,
                    epoch,
                    seek_seq,
                    position_secs,
                    frame,
                } => {
                    if let Some(entry) = self.tab_mut_if_epoch(tab_id, epoch) {
                        let accepted = if let TabMedia::Video(video) = &mut entry.media {
                            // Accept ONLY if still Paused at the exact matching `seek_seq`,
                            // discarding out-of-order stale seek frames and frames arriving after Play.
                            match &mut video.transport {
                                VideoTransport::Paused {
                                    position_secs: cur_pos,
                                    seek_seq: expected_seq,
                                } if *expected_seq == seek_seq => {
                                    *cur_pos = position_secs;
                                    Some(video.snapshot())
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        if let Some(state) = accepted {
                            let generation = entry.next_generation();
                            out.push(MediaEvent::VideoFrame {
                                tab_id,
                                texture_key: texture_key_for_tab(tab_id),
                                generation,
                                position_secs,
                                frame,
                                state,
                            });
                        }
                    }
                }
                WorkerResult::Audio {
                    tab_id,
                    epoch,
                    metadata,
                } => {
                    if let Some(entry) = self.tab_mut_if_epoch(tab_id, epoch) {
                        let audio_state = AudioTabState::new(metadata.clone());
                        let state = audio_state.snapshot();
                        entry.media = TabMedia::Audio(audio_state);
                        out.push(MediaEvent::AudioLoaded {
                            tab_id,
                            metadata,
                            state,
                        });
                    }
                }
                WorkerResult::Pdf {
                    tab_id,
                    epoch,
                    metadata,
                    page_frame,
                } => {
                    if let Some(entry) = self.tab_mut_if_epoch(tab_id, epoch) {
                        let generation = if page_frame.is_some() {
                            entry.next_generation()
                        } else {
                            entry.generation
                        };
                        entry.media = TabMedia::Pdf(PdfTabState {
                            display_path: metadata.display_path.clone(),
                            local_path: metadata.local_path.clone(),
                            page_count: metadata.page_count,
                            current_page: metadata.current_page,
                            page_req_seq: 0,
                        });
                        out.push(MediaEvent::PdfLoaded {
                            tab_id,
                            texture_key: texture_key_for_tab(tab_id),
                            generation,
                            metadata,
                            page_frame,
                        });
                    }
                }
                WorkerResult::PdfPageRendered {
                    tab_id,
                    epoch,
                    page_req_seq,
                    metadata,
                    page_frame,
                } => {
                    if let Some(entry) = self.tab_mut_if_epoch(tab_id, epoch) {
                        let matched = if let TabMedia::Pdf(pdf) = &mut entry.media
                            && pdf.page_req_seq == page_req_seq
                        {
                            pdf.display_path = metadata.display_path.clone();
                            pdf.local_path = metadata.local_path.clone();
                            pdf.page_count = metadata.page_count;
                            pdf.current_page = metadata.current_page;
                            true
                        } else {
                            false
                        };
                        if matched {
                            let generation = if page_frame.is_some() {
                                entry.next_generation()
                            } else {
                                entry.generation
                            };
                            out.push(MediaEvent::PdfPageLoaded {
                                tab_id,
                                texture_key: texture_key_for_tab(tab_id),
                                generation,
                                metadata,
                                page_frame,
                            });
                        }
                    }
                }
                WorkerResult::Error {
                    tab_id,
                    epoch,
                    page_req_seq,
                    error,
                    is_reload,
                } => {
                    if let Some(entry) = self.tabs.get(&tab_id)
                        && entry.epoch == epoch
                    {
                        let stale_page_turn = page_req_seq.is_some_and(|req_seq| {
                            !matches!(&entry.media, TabMedia::Pdf(pdf) if pdf.page_req_seq == req_seq)
                        });
                        if !stale_page_turn {
                            out.push(MediaEvent::LoadError {
                                tab_id,
                                error,
                                is_reload,
                            });
                        }
                    }
                }
            }
        }

        // 2. Advance animated GIF/WebP frames, drain latest video frames & EOF/state changes,
        // and advance active audio playheads.
        for (&tab_id, entry) in &mut self.tabs {
            let mut emit_anim_frame: Option<RgbaFrame> = None;
            let mut emit_video_frame: Option<(RgbaFrame, f64, VideoPlaybackState)> = None;
            let mut emit_video_state: Option<VideoPlaybackState> = None;
            let mut emit_audio_state: Option<AudioPlaybackState> = None;

            match &mut entry.media {
                TabMedia::AnimatedImage(anim) => {
                    if now >= anim.next_frame_at && anim.frames.len() > 1 {
                        anim.current_index = (anim.current_index + 1) % anim.frames.len();
                        let current = &anim.frames[anim.current_index];
                        anim.next_frame_at = now + current.delay;
                        emit_anim_frame = Some(current.frame.clone());
                    }
                }
                TabMedia::Video(video) => {
                    let mut final_frame_opt: Option<(RgbaFrame, f64)> = None;
                    let mut ended_now = false;
                    let mut state_dirty_now = false;

                    if let VideoTransport::Playing {
                        active,
                        position_secs,
                        audio_active,
                    } = &mut video.transport
                        && let Ok(mut slot) = active.slot.lock()
                    {
                        *position_secs = slot.position_secs;
                        *audio_active = slot.audio_active;
                        final_frame_opt = slot.latest_frame.take();
                        if let Some((_, pos)) = &final_frame_opt {
                            *position_secs = *pos;
                        }
                        if slot.ended {
                            ended_now = true;
                            slot.state_dirty = false;
                        } else if slot.state_dirty {
                            state_dirty_now = true;
                            slot.state_dirty = false;
                        }
                    }

                    // Check `slot.ended` BEFORE snapshotting `playing` state so a final frame
                    // arriving in the same poll tick as EOF carries `playing: false`!
                    if ended_now {
                        let prev = std::mem::replace(&mut video.transport, VideoTransport::Ended);
                        if let VideoTransport::Playing { mut active, .. } = prev {
                            active.stop();
                        }
                    }

                    let snap = video.snapshot();
                    if let Some((frame, pos)) = final_frame_opt {
                        emit_video_frame = Some((frame, pos, snap));
                    }
                    if ended_now || (state_dirty_now && emit_video_frame.is_none()) {
                        emit_video_state = Some(snap);
                    }
                }
                TabMedia::Audio(audio) => {
                    if audio.tick() {
                        emit_audio_state = Some(audio.snapshot());
                    }
                }
                TabMedia::Loading | TabMedia::Text | TabMedia::StaticImage | TabMedia::Pdf(_) => {}
            }

            if let Some(frame) = emit_anim_frame {
                let generation = entry.next_generation();
                out.push(MediaEvent::AnimationFrame {
                    texture_key: texture_key_for_tab(tab_id),
                    generation,
                    frame,
                });
            }
            if let Some((frame, position_secs, state)) = emit_video_frame {
                let generation = entry.next_generation();
                out.push(MediaEvent::VideoFrame {
                    tab_id,
                    texture_key: texture_key_for_tab(tab_id),
                    generation,
                    position_secs,
                    frame,
                    state,
                });
            }
            if let Some(state) = emit_video_state {
                out.push(MediaEvent::VideoStateChanged { tab_id, state });
            }
            if let Some(state) = emit_audio_state {
                out.push(MediaEvent::AudioStateChanged { tab_id, state });
            }
        }

        out
    }

    /// Starts or resumes video playback for `tab_id`. Restarts from `0.0` if previously ended.
    pub fn video_play(&mut self, tab_id: ViewerTabId) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(video) = entry.video_mut() else {
            return false;
        };
        let start_secs = match &video.transport {
            VideoTransport::Playing { .. } => return true,
            VideoTransport::Paused { position_secs, .. } => *position_secs,
            VideoTransport::Ended => 0.0,
        };
        match ActiveVideoPlayback::start(
            video.metadata.clone(),
            start_secs,
            video.muted,
            video.looping,
            self.waker.clone(),
        ) {
            Ok(active) => {
                video.transport = VideoTransport::Playing {
                    active,
                    position_secs: start_secs,
                    audio_active: false,
                };
                let state = video.snapshot();
                self.pending_events
                    .push(MediaEvent::VideoStateChanged { tab_id, state });
                true
            }
            Err(err) => {
                warn!("failed to spawn video playback thread: {err}");
                let seek_seq = video.bump_seek_seq();
                video.transport = VideoTransport::Paused {
                    position_secs: start_secs,
                    seek_seq,
                };
                let state = video.snapshot();
                self.pending_events
                    .push(MediaEvent::VideoStateChanged { tab_id, state });
                false
            }
        }
    }

    /// Pauses video playback for `tab_id`, immediately killing and reaping decoder/audio children.
    pub fn video_pause(&mut self, tab_id: ViewerTabId) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(video) = entry.video_mut() else {
            return false;
        };
        if !video.is_playing() {
            return true;
        }
        video.stop_playback();
        let state = video.snapshot();
        self.pending_events
            .push(MediaEvent::VideoStateChanged { tab_id, state });
        true
    }

    /// Toggles video playback between playing and paused for `tab_id`.
    pub fn video_toggle_play(&mut self, tab_id: ViewerTabId) -> bool {
        let is_playing = self
            .tabs
            .get(&tab_id)
            .and_then(TabEntry::video)
            .is_some_and(VideoTabState::is_playing);
        if is_playing {
            self.video_pause(tab_id)
        } else {
            self.video_play(tab_id)
        }
    }

    /// Seeks video playback for `tab_id` to `position_secs`.
    pub fn video_seek(&mut self, tab_id: ViewerTabId, position_secs: f64) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let epoch = entry.epoch;
        let Some(video) = entry.video_mut() else {
            return false;
        };

        let clamped = video.clamp_pos(position_secs);
        let was_playing = video.is_playing();
        video.stop_playback();

        if was_playing {
            match ActiveVideoPlayback::start(
                video.metadata.clone(),
                clamped,
                video.muted,
                video.looping,
                self.waker.clone(),
            ) {
                Ok(active) => {
                    video.transport = VideoTransport::Playing {
                        active,
                        position_secs: clamped,
                        audio_active: false,
                    };
                }
                Err(err) => {
                    warn!("failed to spawn video playback thread on seek: {err}");
                    let seek_seq = video.bump_seek_seq();
                    video.transport = VideoTransport::Paused {
                        position_secs: clamped,
                        seek_seq,
                    };
                }
            }
        } else {
            let seek_seq = video.bump_seek_seq();
            video.transport = VideoTransport::Paused {
                position_secs: clamped,
                seek_seq,
            };
            let path = video.metadata.local_path.clone();
            let rw = video.metadata.render_width;
            let rh = video.metadata.render_height;
            let duration = video.metadata.duration_secs;
            let tx = self.tx.clone();
            let pending = Arc::clone(&self.pending_loads);
            let pending_worker = Arc::clone(&self.pending_loads);
            let waker = self.waker.clone();

            pending.fetch_add(1, Ordering::SeqCst);
            let spawn_res = thread::Builder::new()
                .name("omarex-video-seek".to_owned())
                .spawn(move || {
                    let frame_res =
                        extract_video_frame_rgba(&path, clamped, rw, rh).or_else(|_| {
                            let fallback = (duration - 0.1).max(0.0);
                            extract_video_frame_rgba(&path, fallback, rw, rh)
                        });
                    pending_worker.fetch_sub(1, Ordering::SeqCst);
                    if let Ok(frame) = frame_res {
                        let _ = tx.send(WorkerResult::VideoSeekFrame {
                            tab_id,
                            epoch,
                            seek_seq,
                            position_secs: clamped,
                            frame,
                        });
                        if let Some(wake) = waker {
                            wake();
                        }
                    }
                });
            if let Err(err) = spawn_res {
                pending.fetch_sub(1, Ordering::SeqCst);
                warn!("failed to spawn video seek thread: {err}");
            }
        }

        let state = video.snapshot();
        self.pending_events
            .push(MediaEvent::VideoStateChanged { tab_id, state });
        true
    }

    /// Mutes or unmutes video audio for `tab_id`.
    pub fn video_set_muted(&mut self, tab_id: ViewerTabId, muted: bool) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(video) = entry.video_mut() else {
            return false;
        };
        video.muted = muted;
        if let VideoTransport::Playing {
            active,
            audio_active,
            ..
        } = &mut video.transport
        {
            active.set_muted(&video.metadata.local_path, video.metadata.has_audio, muted);
            if muted {
                *audio_active = false;
            }
        }
        let state = video.snapshot();
        self.pending_events
            .push(MediaEvent::VideoStateChanged { tab_id, state });
        true
    }

    /// Enables or disables looping playback for `tab_id`.
    pub fn video_set_loop(&mut self, tab_id: ViewerTabId, looping: bool) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(video) = entry.video_mut() else {
            return false;
        };
        video.looping = looping;
        if let VideoTransport::Playing { active, .. } = &video.transport {
            active.set_looping(looping);
        }
        let state = video.snapshot();
        self.pending_events
            .push(MediaEvent::VideoStateChanged { tab_id, state });
        true
    }

    /// Returns the current [`VideoPlaybackState`] snapshot for `tab_id`, if it is a loaded video tab.
    pub fn video_state(&self, tab_id: ViewerTabId) -> Option<VideoPlaybackState> {
        self.tabs
            .get(&tab_id)
            .and_then(TabEntry::video)
            .map(VideoTabState::snapshot)
    }

    /// Starts or resumes audio playback for `tab_id`. Restarts from `0.0` if previously ended.
    pub fn audio_play(&mut self, tab_id: ViewerTabId) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(audio) = entry.audio_mut() else {
            return false;
        };
        let start_secs = match &audio.transport {
            AudioTransport::Playing(_) => return true,
            AudioTransport::Paused { position_secs } => audio.clamp_pos(*position_secs),
            AudioTransport::Ended => 0.0,
        };
        audio.transport = AudioTransport::Playing(ActiveAudioPlayback::start(
            &audio.metadata.local_path,
            start_secs,
            audio.muted,
        ));
        let state = audio.snapshot();
        self.pending_events
            .push(MediaEvent::AudioStateChanged { tab_id, state });
        true
    }

    /// Pauses audio playback for `tab_id`, immediately reaping any spawned player child.
    pub fn audio_pause(&mut self, tab_id: ViewerTabId) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(audio) = entry.audio_mut() else {
            return false;
        };
        if !audio.is_playing() {
            return true;
        }
        audio.stop_playback();
        let state = audio.snapshot();
        self.pending_events
            .push(MediaEvent::AudioStateChanged { tab_id, state });
        true
    }

    /// Toggles audio playback between playing and paused for `tab_id`.
    pub fn audio_toggle_play(&mut self, tab_id: ViewerTabId) -> bool {
        let is_playing = self
            .tabs
            .get(&tab_id)
            .and_then(TabEntry::audio)
            .is_some_and(AudioTabState::is_playing);
        if is_playing {
            self.audio_pause(tab_id)
        } else {
            self.audio_play(tab_id)
        }
    }

    /// Seeks audio playback for `tab_id` to `position_secs`.
    pub fn audio_seek(&mut self, tab_id: ViewerTabId, position_secs: f64) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(audio) = entry.audio_mut() else {
            return false;
        };
        let clamped = audio.clamp_pos(position_secs);
        let was_playing = audio.is_playing();
        audio.stop_playback();
        if was_playing {
            audio.transport = AudioTransport::Playing(ActiveAudioPlayback::start(
                &audio.metadata.local_path,
                clamped,
                audio.muted,
            ));
        } else {
            audio.transport = AudioTransport::Paused {
                position_secs: clamped,
            };
        }
        let state = audio.snapshot();
        self.pending_events
            .push(MediaEvent::AudioStateChanged { tab_id, state });
        true
    }

    /// Mutes or unmutes audio playback for `tab_id`.
    pub fn audio_set_muted(&mut self, tab_id: ViewerTabId, muted: bool) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(audio) = entry.audio_mut() else {
            return false;
        };
        audio.muted = muted;
        if audio.is_playing() {
            audio.stop_playback();
            let pos = match &audio.transport {
                AudioTransport::Paused { position_secs } => audio.clamp_pos(*position_secs),
                AudioTransport::Ended | AudioTransport::Playing(_) => 0.0,
            };
            audio.transport = AudioTransport::Playing(ActiveAudioPlayback::start(
                &audio.metadata.local_path,
                pos,
                muted,
            ));
        }
        let state = audio.snapshot();
        self.pending_events
            .push(MediaEvent::AudioStateChanged { tab_id, state });
        true
    }

    /// Enables or disables looping for audio tab `tab_id`.
    pub fn audio_set_loop(&mut self, tab_id: ViewerTabId, looping: bool) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let Some(audio) = entry.audio_mut() else {
            return false;
        };
        audio.looping = looping;
        let state = audio.snapshot();
        self.pending_events
            .push(MediaEvent::AudioStateChanged { tab_id, state });
        true
    }

    /// Returns the current [`AudioPlaybackState`] snapshot for `tab_id`, if loaded.
    pub fn audio_state(&self, tab_id: ViewerTabId) -> Option<AudioPlaybackState> {
        self.tabs
            .get(&tab_id)
            .and_then(TabEntry::audio)
            .map(AudioTabState::snapshot)
    }

    /// Asynchronously renders and extracts `page` (1-based) for an open PDF tab.
    pub fn pdf_goto_page(&mut self, tab_id: ViewerTabId, page: usize) -> bool {
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return false;
        };
        let epoch = entry.epoch;
        let Some(pdf) = entry.pdf_mut() else {
            return false;
        };
        let target = page.clamp(1, pdf.page_count.max(1));
        if target == pdf.current_page {
            return false;
        }
        let prev_page = pdf.current_page;
        let prev_req_seq = pdf.page_req_seq;
        pdf.current_page = target;
        pdf.page_req_seq = pdf.page_req_seq.saturating_add(1);
        let req_seq = pdf.page_req_seq;
        let path = pdf.local_path.clone();
        let display_path = pdf.display_path.clone();
        let tx = self.tx.clone();
        let pending = Arc::clone(&self.pending_loads);
        let pending_worker = Arc::clone(&self.pending_loads);
        let waker = self.waker.clone();

        pending.fetch_add(1, Ordering::SeqCst);
        let spawn_res = thread::Builder::new()
            .name("omarex-pdf-page".to_owned())
            .spawn(move || {
                let res = match load_pdf_document_page(&path, Some(&display_path), target) {
                    Ok((metadata, page_frame)) => WorkerResult::PdfPageRendered {
                        tab_id,
                        epoch,
                        page_req_seq: req_seq,
                        metadata,
                        page_frame,
                    },
                    Err(error) => WorkerResult::Error {
                        tab_id,
                        epoch,
                        page_req_seq: Some(req_seq),
                        error,
                        is_reload: false,
                    },
                };
                pending_worker.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(res);
                if let Some(wake) = waker {
                    wake();
                }
            });
        if let Err(err) = spawn_res {
            pending.fetch_sub(1, Ordering::SeqCst);
            warn!("failed to spawn PDF page render thread: {err}");
            pdf.current_page = prev_page;
            pdf.page_req_seq = prev_req_seq;
            return false;
        }
        true
    }

    /// Closes `tab_id`, stopping any active video/audio playback, animation, and `notify` watch.
    pub fn close_tab(&mut self, tab_id: ViewerTabId) {
        self.watcher.unwatch_tab(tab_id);
        if let Some(mut entry) = self.tabs.remove(&tab_id) {
            entry.stop_media();
        }
    }

    /// Closes all tabs and stops all active media workers, processes, and `notify` watches.
    pub fn close_all(&mut self) {
        self.watcher.unwatch_all();
        for (_, mut entry) in self.tabs.drain() {
            entry.stop_media();
        }
    }

    /// Returns the earliest [`Instant`] at which the `winit` event loop should wake up to display
    /// the next animated image, video frame, audio playhead tick, debounced reload, or pending load.
    /// Returns `None` when completely idle so `winit` can sleep with 0% CPU usage.
    pub fn next_wakeup_instant(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;

        if !self.pending_events.is_empty() {
            return Some(Instant::now());
        }

        if self.pending_loads.load(Ordering::SeqCst) > 0 {
            earliest = Some(Instant::now() + PENDING_LOAD_WAKEUP_INTERVAL);
        }

        if let Some(reload_at) = self.watcher.earliest_deadline() {
            earliest = Some(match earliest {
                Some(prev) => prev.min(reload_at),
                None => reload_at,
            });
        }

        for entry in self.tabs.values() {
            match &entry.media {
                TabMedia::AnimatedImage(anim) if anim.frames.len() > 1 => {
                    earliest = Some(match earliest {
                        Some(prev) => prev.min(anim.next_frame_at),
                        None => anim.next_frame_at,
                    });
                }
                TabMedia::Audio(audio) if audio.is_playing() => {
                    let due = Instant::now() + AUDIO_PLAYBACK_WAKEUP_INTERVAL;
                    earliest = Some(match earliest {
                        Some(prev) => prev.min(due),
                        None => due,
                    });
                }
                TabMedia::Video(video) => {
                    if let VideoTransport::Playing { active, .. } = &video.transport
                        && let Ok(slot) = active.slot.lock()
                    {
                        if slot.latest_frame.is_some() || slot.ended || slot.state_dirty {
                            return Some(Instant::now());
                        }
                        if let Some(due) = slot.next_frame_due {
                            earliest = Some(match earliest {
                                Some(prev) => prev.min(due),
                                None => due,
                            });
                        }
                    }
                }
                TabMedia::Loading
                | TabMedia::Text
                | TabMedia::StaticImage
                | TabMedia::AnimatedImage(_)
                | TabMedia::Audio(_)
                | TabMedia::Pdf(_) => {}
            }
        }

        earliest
    }

    /// Returns `true` if any tab has active video/audio playback or an animated image running.
    #[cfg(test)]
    pub fn has_active_playback(&self) -> bool {
        self.tabs.values().any(|entry| match &entry.media {
            TabMedia::AnimatedImage(anim) => anim.frames.len() > 1,
            TabMedia::Video(video) => video.is_playing(),
            TabMedia::Audio(audio) => audio.is_playing(),
            TabMedia::Loading | TabMedia::Text | TabMedia::StaticImage | TabMedia::Pdf(_) => false,
        })
    }

    /// Returns the number of tracked tabs currently open in the backend.
    #[cfg(test)]
    pub fn active_tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Returns the number of distinct parent directories actively watched via `notify`.
    #[cfg(test)]
    pub fn watched_dir_count(&self) -> usize {
        self.watcher.watched_dir_count()
    }

    fn reset_tab_epoch(&mut self, tab_id: ViewerTabId) -> u64 {
        self.epoch_counter = self.epoch_counter.saturating_add(1);
        let epoch = self.epoch_counter;
        if let Some(prev) = self.tabs.get_mut(&tab_id) {
            prev.stop_media();
            prev.epoch = epoch;
        } else {
            self.tabs.insert(tab_id, TabEntry::new(epoch));
        }
        epoch
    }

    fn tab_mut_if_epoch(&mut self, tab_id: ViewerTabId, epoch: u64) -> Option<&mut TabEntry> {
        let entry = self.tabs.get_mut(&tab_id)?;
        (entry.epoch == epoch).then_some(entry)
    }

    fn spawn_load_task(
        &mut self,
        tab_id: ViewerTabId,
        display_path: String,
        local_path: PathBuf,
        kind: MediaKind,
        initial_page: usize,
        is_reload: bool,
    ) {
        let epoch = self.reset_tab_epoch(tab_id);
        let tx = self.tx.clone();
        let pending = Arc::clone(&self.pending_loads);
        let pending_worker = Arc::clone(&self.pending_loads);
        let waker = self.waker.clone();

        pending.fetch_add(1, Ordering::SeqCst);
        let spawn_res = thread::Builder::new()
            .name("omarex-media-load".to_owned())
            .spawn(move || {
                let res = execute_load(
                    tab_id,
                    epoch,
                    display_path,
                    local_path,
                    kind,
                    initial_page,
                    is_reload,
                );
                pending_worker.fetch_sub(1, Ordering::SeqCst);
                let _ = tx.send(res);
                if let Some(wake) = waker {
                    wake();
                }
            });
        if let Err(err) = spawn_res {
            pending.fetch_sub(1, Ordering::SeqCst);
            warn!("failed to spawn media loader thread: {err}");
            self.pending_events.push(MediaEvent::LoadError {
                tab_id,
                error: format!("failed to spawn media loader thread: {err}"),
                is_reload,
            });
        }
    }
}

impl Drop for MediaViewerBackend {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn execute_load(
    tab_id: ViewerTabId,
    epoch: u64,
    display_path: String,
    local_path: PathBuf,
    kind: MediaKind,
    initial_page: usize,
    is_reload: bool,
) -> WorkerResult {
    let resolved = kind.resolve(&local_path);
    match resolved {
        MediaKind::Text | MediaKind::Auto => match load_text_file(&local_path, Some(&display_path))
        {
            Ok(mut content) => {
                if is_markdown_path(&local_path, &display_path) {
                    content.inline_images =
                        extract_inline_markdown_images(&local_path, &content.lines);
                } else if crate::html_renderer::is_html_path(&local_path, &display_path) {
                    match crate::html_renderer::render_html_file_to_tiles(&local_path) {
                        Ok(doc) => content.html_preview = Some(doc),
                        Err(err) => {
                            warn!(
                                path = %local_path.display(),
                                "HTML preview render failed, falling back to source: {err}"
                            );
                            content.html_preview_notice = Some(err);
                        }
                    }
                }
                content.git_diff = compute_git_diff(&local_path);
                WorkerResult::Text {
                    tab_id,
                    epoch,
                    content,
                    is_reload,
                }
            }
            Err(error) => WorkerResult::Error {
                tab_id,
                epoch,
                page_req_seq: None,
                error,
                is_reload,
            },
        },
        MediaKind::Image => match decode_image_file(&local_path) {
            Ok(decoded) => WorkerResult::Image {
                tab_id,
                epoch,
                decoded,
            },
            Err(error) => WorkerResult::Error {
                tab_id,
                epoch,
                page_req_seq: None,
                error,
                is_reload,
            },
        },
        MediaKind::Video => match probe_video_metadata(&local_path, Some(&display_path)) {
            Ok(metadata) => {
                let poster_frame = extract_representative_poster_rgba(
                    &local_path,
                    metadata.duration_secs,
                    metadata.render_width,
                    metadata.render_height,
                )
                .ok();
                WorkerResult::Video {
                    tab_id,
                    epoch,
                    metadata,
                    poster_frame,
                }
            }
            Err(error) => WorkerResult::Error {
                tab_id,
                epoch,
                page_req_seq: None,
                error,
                is_reload,
            },
        },
        MediaKind::Audio => {
            match probe_audio_metadata_and_peaks(&local_path, Some(&display_path)) {
                Ok(metadata) => WorkerResult::Audio {
                    tab_id,
                    epoch,
                    metadata,
                },
                Err(error) => WorkerResult::Error {
                    tab_id,
                    epoch,
                    page_req_seq: None,
                    error,
                    is_reload,
                },
            }
        }
        MediaKind::Pdf => {
            match load_pdf_document_page(&local_path, Some(&display_path), initial_page) {
                Ok((metadata, page_frame)) => WorkerResult::Pdf {
                    tab_id,
                    epoch,
                    metadata,
                    page_frame,
                },
                Err(error) => WorkerResult::Error {
                    tab_id,
                    epoch,
                    page_req_seq: None,
                    error,
                    is_reload,
                },
            }
        }
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame, Rgba, RgbaImage};
    use std::sync::atomic::AtomicUsize;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "omarex_media_viewer_test_{}_{}_{}",
                label,
                std::process::id(),
                n
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn wait_for_event(backend: &mut MediaViewerBackend, timeout: Duration) -> Option<MediaEvent> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let events = backend.poll_events();
            if let Some(first) = events.into_iter().next() {
                return Some(first);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn ffmpeg_available() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn ffprobe_available() -> bool {
        Command::new("ffprobe")
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn text_loader_handles_utf8_crlf_and_lossy_fallback() {
        let tmp = TempDirGuard::new("text");
        let utf8_path = tmp.path.join("notes.rs");
        fs::write(
            &utf8_path,
            "fn main() {\r\n    println!(\"Grüße 🚀\");\r\n}",
        )
        .unwrap();

        let loaded = load_text_file(&utf8_path, None).expect("load utf8 text");
        assert_eq!(loaded.lines.len(), 3);
        assert_eq!(loaded.lines[0], "fn main() {");
        assert_eq!(loaded.lines[1], "    println!(\"Grüße 🚀\");");
        assert_eq!(loaded.lines[2], "}");

        // Single invalid UTF-8 byte in an otherwise valid text file -> lossy UTF-8, NOT binary.
        let lossy_path = tmp.path.join("latin1.txt");
        let mut raw = b"hello world line one\nsecond line with one bad byte: ".to_vec();
        raw.push(0xFF);
        raw.extend_from_slice(b" end\n");
        fs::write(&lossy_path, &raw).unwrap();

        assert!(!is_likely_binary(&raw));
        let lossy = load_text_file(&lossy_path, None).expect("load lossy text");
        assert!(lossy.lines[1].contains('\u{FFFD}'));
    }

    #[test]
    fn binary_detection_flags_nul_bytes_and_produces_hex_preview() {
        let tmp = TempDirGuard::new("binary");
        let bin_path = tmp.path.join("blob.bin");
        let mut data = vec![0x7F, b'E', b'L', b'F', 0x02, 0x01, 0x01, 0x00];
        data.extend_from_slice(&[0u8; 32]);
        fs::write(&bin_path, &data).unwrap();

        assert!(is_likely_binary(&data));
        assert!(!is_likely_binary(
            "Hello Über 日本語\nLine 2\tOK".as_bytes()
        ));

        let loaded = load_text_file(&bin_path, None).expect("load binary");
        assert!(!loaded.lines.is_empty());
        assert!(loaded.lines[0].contains("Binary file"));
        assert!(loaded.lines[1].contains("7f 45 4c 46"));
    }

    #[test]
    fn decodes_png_webp_bmp_and_animated_gif_with_frame_delays() {
        let tmp = TempDirGuard::new("images");

        // 1. PNG
        let mut png_img = RgbaImage::new(16, 10);
        png_img.put_pixel(3, 4, Rgba([255, 64, 32, 200]));
        let png_path = tmp.path.join("sample.png");
        png_img.save(&png_path).expect("save png");

        let decoded_png = decode_image_file(&png_path).expect("decode png");
        assert_eq!(decoded_png.metadata.width, 16);
        assert_eq!(decoded_png.metadata.height, 10);
        assert_eq!(decoded_png.metadata.format_label, "PNG");
        assert_eq!(decoded_png.frames.len(), 1);
        let idx = ((4 * 16) + 3) * 4;
        assert_eq!(
            &decoded_png.frames[0].frame.rgba[idx..idx + 4],
            &[255, 64, 32, 200]
        );

        // 2. WebP
        let webp_path = tmp.path.join("sample.webp");
        png_img
            .save_with_format(&webp_path, ImageFormat::WebP)
            .expect("save webp");
        let decoded_webp = decode_image_file(&webp_path).expect("decode webp");
        assert_eq!(decoded_webp.metadata.width, 16);
        assert_eq!(decoded_webp.metadata.height, 10);
        assert_eq!(decoded_webp.metadata.format_label, "WebP");
        assert_eq!(decoded_webp.frames[0].frame.rgba.len(), 16 * 10 * 4);

        // 3. Animated GIF (2 frames with distinct delays)
        let gif_path = tmp.path.join("anim.gif");
        {
            let file = File::create(&gif_path).expect("create gif");
            let mut enc = GifEncoder::new(file);
            enc.set_repeat(Repeat::Infinite).expect("set repeat");

            let f1 = RgbaImage::from_pixel(8, 8, Rgba([255, 0, 0, 255]));
            let f2 = RgbaImage::from_pixel(8, 8, Rgba([0, 0, 255, 255]));
            enc.encode_frame(Frame::from_parts(
                f1,
                0,
                0,
                Delay::from_numer_denom_ms(60, 1),
            ))
            .expect("encode frame 1");
            enc.encode_frame(Frame::from_parts(
                f2,
                0,
                0,
                Delay::from_numer_denom_ms(120, 1),
            ))
            .expect("encode frame 2");
        }

        let decoded_gif = decode_image_file(&gif_path).expect("decode gif");
        assert_eq!(decoded_gif.frames.len(), 2);
        assert_eq!(decoded_gif.metadata.format_label, "GIF (Animated)");
        assert_eq!(decoded_gif.frames[0].delay, Duration::from_millis(60));
        assert_eq!(decoded_gif.frames[1].delay, Duration::from_millis(120));
    }

    #[test]
    fn decodes_svg_into_straight_alpha_rgba8() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32" viewBox="0 0 64 32">
            <rect x="0" y="0" width="64" height="32" fill="#22aa44"/>
        </svg>"##;

        let decoded = decode_image_bytes(svg, Some("svg"), svg.len() as u64).expect("decode svg");
        assert_eq!(decoded.metadata.width, 64);
        assert_eq!(decoded.metadata.height, 32);
        assert_eq!(decoded.metadata.format_label, "SVG");
        assert_eq!(decoded.frames.len(), 1);
        assert_eq!(decoded.frames[0].frame.rgba.len(), 64 * 32 * 4);
        // Center pixel should be #22aa44ff.
        let center = ((16 * 64) + 32) * 4;
        assert_eq!(
            &decoded.frames[0].frame.rgba[center..center + 4],
            &[0x22, 0xaa, 0x44, 0xff]
        );
    }

    #[test]
    fn backend_async_load_and_remote_file_ingestion_work() {
        let tmp = TempDirGuard::new("backend");
        let txt_path = tmp.path.join("hello.md");
        fs::write(&txt_path, "# Title\nBody line").unwrap();

        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_clone = Arc::clone(&wake_count);
        let mut backend = MediaViewerBackend::new();
        backend.set_waker(Arc::new(move || {
            wake_clone.fetch_add(1, Ordering::SeqCst);
        }));

        backend.request_load_local(1, &txt_path, MediaKind::Auto);
        let ev = wait_for_event(&mut backend, Duration::from_secs(3)).expect("text event");
        match ev {
            MediaEvent::TextLoaded {
                tab_id,
                content,
                is_reload: false,
            } => {
                assert_eq!(tab_id, 1);
                assert_eq!(content.lines, vec!["# Title", "Body line"]);
            }
            other => panic!("expected TextLoaded, got {other:?}"),
        }
        assert!(wake_count.load(Ordering::SeqCst) >= 1);

        // Remote file ingestion decodes a downloaded file while preserving display_path context.
        let svg_bytes =
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><circle cx="8" cy="8" r="6" fill="red"/></svg>"#;
        let cached_svg = tmp.path.join("remote_icon.svg");
        fs::write(&cached_svg, svg_bytes).unwrap();
        assert!(
            viewer_remote_cache_dir()
                .to_string_lossy()
                .contains("viewer-remote")
        );
        backend.ingest_remote_file(
            2,
            "/Users/mike/Pictures/icon.svg",
            &cached_svg,
            MediaKind::Image,
        );
        let ev2 = wait_for_event(&mut backend, Duration::from_secs(3)).expect("remote image");
        match ev2 {
            MediaEvent::ImageLoaded {
                tab_id,
                metadata,
                frame,
                ..
            } => {
                assert_eq!(tab_id, 2);
                assert_eq!(metadata.format_label, "SVG");
                assert_eq!(frame.width, 16);
                assert_eq!(frame.height, 16);
            }
            other => panic!("expected ImageLoaded, got {other:?}"),
        }

        backend.close_tab(1);
        backend.close_tab(2);
        assert_eq!(backend.active_tab_count(), 0);
        assert!(backend.next_wakeup_instant().is_none());
    }

    #[test]
    fn video_probe_poster_playback_seek_and_clean_process_shutdown() {
        if !ffmpeg_available() || !ffprobe_available() {
            eprintln!("skipping video test: ffmpeg/ffprobe not on PATH");
            return;
        }

        let tmp = TempDirGuard::new("video");
        let mp4_path = tmp.path.join("tiny_test.mp4");

        // Generate a tiny 1-second 64x48 @ 15fps MP4 with a silent audio track.
        let status = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x48:r=15:d=1",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-t",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&mp4_path)
            .status()
            .expect("run ffmpeg to generate test mp4");
        assert!(status.success(), "ffmpeg test clip generation failed");

        let meta = probe_video_metadata(&mp4_path, None).expect("probe mp4");
        assert_eq!(meta.width, 64);
        assert_eq!(meta.height, 48);
        assert_eq!(meta.render_width, 64);
        assert_eq!(meta.render_height, 48);
        assert!(meta.duration_secs >= 0.8 && meta.duration_secs <= 1.5);
        assert!(meta.has_audio);
        assert_eq!(meta.video_codec, "H.264");

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local(42, &mp4_path, MediaKind::Video);

        let loaded = wait_for_event(&mut backend, Duration::from_secs(5)).expect("video loaded");
        match loaded {
            MediaEvent::VideoLoaded {
                tab_id,
                poster_frame,
                metadata,
                ..
            } => {
                assert_eq!(tab_id, 42);
                assert_eq!(metadata.width, 64);
                let poster = poster_frame.expect("first-frame poster RGBA");
                assert_eq!(poster.width, 64);
                assert_eq!(poster.height, 48);
                assert_eq!(poster.rgba.len(), 64 * 48 * 4);
                // Blue frame: B channel should dominate R channel.
                let px = &poster.rgba[0..4];
                assert!(px[2] > px[0], "expected blue poster pixel, got {px:?}");
            }
            other => panic!("expected VideoLoaded, got {other:?}"),
        }

        // Start muted playback and verify streaming frames arrive and wakeup instant is set.
        assert!(backend.video_set_muted(42, true));
        assert!(backend.video_set_loop(42, true));
        assert!(backend.video_play(42));
        assert!(backend.has_active_playback());
        assert!(backend.next_wakeup_instant().is_some());

        let mut got_video_frame = false;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            for ev in backend.poll_events() {
                if let MediaEvent::VideoFrame { tab_id, frame, .. } = ev {
                    assert_eq!(tab_id, 42);
                    assert_eq!(frame.rgba.len(), 64 * 48 * 4);
                    got_video_frame = true;
                }
            }
            if got_video_frame {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            got_video_frame,
            "expected at least one streamed video frame"
        );

        // Pause, seek while paused (produces seek preview frame), then close & verify clean stop.
        assert!(backend.video_pause(42));
        assert!(!backend.has_active_playback());
        assert!(backend.video_seek(42, 0.5));

        let mut got_seek_frame = false;
        let seek_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < seek_deadline {
            for ev in backend.poll_events() {
                if let MediaEvent::VideoFrame {
                    tab_id,
                    position_secs,
                    ..
                } = ev
                {
                    assert_eq!(tab_id, 42);
                    assert!((position_secs - 0.5).abs() < 0.05);
                    got_seek_frame = true;
                }
            }
            if got_seek_frame {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(got_seek_frame, "expected seek preview frame while paused");

        backend.close_tab(42);
        assert_eq!(backend.active_tab_count(), 0);
        assert!(!backend.has_active_playback());
    }

    #[test]
    fn backend_advances_animated_gif_frames_and_schedules_wakeup() {
        let tmp = TempDirGuard::new("anim_gif_backend");
        let gif_path = tmp.path.join("loop.gif");
        {
            let file = File::create(&gif_path).expect("create gif");
            let mut enc = GifEncoder::new(file);
            enc.set_repeat(Repeat::Infinite).expect("set repeat");

            let f1 = RgbaImage::from_pixel(4, 4, Rgba([255, 0, 0, 255]));
            let f2 = RgbaImage::from_pixel(4, 4, Rgba([0, 255, 0, 255]));
            enc.encode_frame(Frame::from_parts(
                f1,
                0,
                0,
                Delay::from_numer_denom_ms(30, 1),
            ))
            .expect("frame 1");
            enc.encode_frame(Frame::from_parts(
                f2,
                0,
                0,
                Delay::from_numer_denom_ms(30, 1),
            ))
            .expect("frame 2");
        }

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local(7, &gif_path, MediaKind::Image);

        let loaded = wait_for_event(&mut backend, Duration::from_secs(3)).expect("gif loaded");
        let loaded_gen = match loaded {
            MediaEvent::ImageLoaded {
                tab_id,
                generation,
                metadata,
                ..
            } => {
                assert_eq!(tab_id, 7);
                assert_eq!(metadata.format_label, "GIF (Animated)");
                generation
            }
            other => panic!("expected ImageLoaded, got {other:?}"),
        };

        assert!(backend.has_active_playback());
        assert!(backend.next_wakeup_instant().is_some());

        let mut saw_next_frame = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            for ev in backend.poll_events() {
                if let MediaEvent::AnimationFrame {
                    texture_key,
                    generation,
                    frame,
                } = ev
                {
                    assert_eq!(texture_key, texture_key_for_tab(7));
                    assert!(generation > loaded_gen);
                    assert_eq!(frame.width, 4);
                    assert_eq!(frame.height, 4);
                    saw_next_frame = true;
                }
            }
            if saw_next_frame {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_next_frame, "expected AnimationFrame tick from backend");

        backend.close_tab(7);
        assert!(!backend.has_active_playback());
        assert!(backend.next_wakeup_instant().is_none());
    }

    #[test]
    fn poster_extraction_skips_black_fade_in_and_keeps_position_zero() {
        // 1. Pure black frame -> near-black/flat.
        let black = RgbaFrame {
            width: 32,
            height: 32,
            rgba: [0, 0, 0, 255].repeat(32 * 32),
        };
        assert!(frame_is_near_black_or_flat(&black));

        // 2. Dark background with bright foreground stripe (dark-mode title card) -> NOT flat.
        let mut dark_with_text = [8, 8, 12, 255].repeat(32 * 32);
        for px in dark_with_text.as_chunks_mut::<4>().0.iter_mut().take(128) {
            *px = [240, 240, 245, 255];
        }
        let title_card = RgbaFrame {
            width: 32,
            height: 32,
            rgba: dark_with_text,
        };
        assert!(!frame_is_near_black_or_flat(&title_card));

        if !ffmpeg_available() || !ffprobe_available() {
            return;
        }

        // 3. Real 3-second fade-in-from-black MP4 -> poster probes forward past black t=0.0s,
        //    while initial playback state remains at position_secs == 0.0.
        let tmp = TempDirGuard::new("fade_in_video");
        let mp4_path = tmp.path.join("fade_in.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x48:rate=15:duration=3",
                "-vf",
                "fade=t=in:st=0:d=0.8",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&mp4_path)
            .status()
            .expect("generate fade-in mp4");
        assert!(status.success(), "ffmpeg fade-in clip generation failed");

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local(99, &mp4_path, MediaKind::Video);
        let loaded = wait_for_event(&mut backend, Duration::from_secs(5)).expect("video loaded");
        match loaded {
            MediaEvent::VideoLoaded {
                tab_id,
                poster_frame,
                state,
                ..
            } => {
                assert_eq!(tab_id, 99);
                assert!((state.position_secs - 0.0).abs() < f64::EPSILON);
                let poster = poster_frame.expect("non-black poster frame");
                assert!(
                    !frame_is_near_black_or_flat(&poster),
                    "expected non-black poster frame for fade-in video"
                );
            }
            other => panic!("expected VideoLoaded, got {other:?}"),
        }
        backend.close_tab(99);
    }

    fn build_two_page_test_pdf() -> Vec<u8> {
        // Minimal valid 2-page PDF with distinct visual content on Page 1 (large black block)
        // vs Page 2 (small right-side rectangle) so `pdftoppm` renders visibly distinct PNGs.
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::new();

        let obj1 = b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n";
        let obj2 = b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>\nendobj\n";
        let obj3 = b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>\nendobj\n";
        let stream1 = b"0 0 0 rg 10 10 180 80 re f\n";
        let obj4 = format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
            stream1.len(),
            std::str::from_utf8(stream1).unwrap()
        );
        let obj5 = b"5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 6 0 R >>\nendobj\n";
        let stream2 = b"0.2 0.2 0.2 rg 20 120 140 60 re f\n";
        let obj6 = format!(
            "6 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
            stream2.len(),
            std::str::from_utf8(stream2).unwrap()
        );

        let objects: [&[u8]; 6] = [obj1, obj2, obj3, obj4.as_bytes(), obj5, obj6.as_bytes()];
        for o in objects {
            offsets.push(pdf.len());
            pdf.extend_from_slice(o);
        }
        let xref_pos = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", offsets.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[test]
    fn f10_notify_watches_in_place_atomic_rename_symlink_and_unwatches_cleanly() {
        let tmp = TempDirGuard::new("notify_reload");
        let file_a = tmp.path.join("watched.rs");
        fs::write(&file_a, "fn v1() {}").unwrap();

        let target_dir = tmp.path.join("real_dir");
        fs::create_dir_all(&target_dir).unwrap();
        let real_target = target_dir.join("target.txt");
        fs::write(&real_target, "sym v1").unwrap();
        let link_path = tmp.path.join("link.txt");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_target, &link_path).unwrap();

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local(1, &file_a, MediaKind::Text);
        match wait_for_event(&mut backend, Duration::from_secs(3)).expect("initial load") {
            MediaEvent::TextLoaded {
                content, is_reload, ..
            } => {
                assert!(!is_reload);
                assert_eq!(content.lines, vec!["fn v1() {}"]);
            }
            other => panic!("expected TextLoaded, got {other:?}"),
        }
        assert_eq!(backend.watched_dir_count(), 1);

        // 1. In-place modification triggers debounced `is_reload == true`.
        fs::write(&file_a, "fn v2() {}").unwrap();
        let ev1 = wait_for_event(&mut backend, Duration::from_secs(3)).expect("in-place reload");
        match ev1 {
            MediaEvent::TextLoaded {
                content, is_reload, ..
            } => {
                assert!(is_reload);
                assert_eq!(content.lines, vec!["fn v2() {}"]);
            }
            other => panic!("expected reload TextLoaded, got {other:?}"),
        }

        // 2. Atomic write-temp + rename (`sed -i` / `vim` pattern) triggers reload.
        let tmp_write = tmp.path.join("watched.rs.tmp");
        fs::write(&tmp_write, "fn v3() {}").unwrap();
        fs::rename(&tmp_write, &file_a).unwrap();
        let ev2 = wait_for_event(&mut backend, Duration::from_secs(3)).expect("rename reload");
        match ev2 {
            MediaEvent::TextLoaded {
                content, is_reload, ..
            } => {
                assert!(is_reload);
                assert_eq!(content.lines, vec!["fn v3() {}"]);
            }
            other => panic!("expected rename reload TextLoaded, got {other:?}"),
        }

        // 3. Symlink watches target parent dir too and reloads when target edits.
        #[cfg(unix)]
        {
            backend.request_load_local(2, &link_path, MediaKind::Text);
            let _ = wait_for_event(&mut backend, Duration::from_secs(3)).expect("symlink load");
            assert_eq!(backend.watched_dir_count(), 2);
            fs::write(&real_target, "sym v2").unwrap();
            let ev3 = wait_for_event(&mut backend, Duration::from_secs(3)).expect("symlink reload");
            match ev3 {
                MediaEvent::TextLoaded {
                    tab_id,
                    content,
                    is_reload,
                } => {
                    assert_eq!(tab_id, 2);
                    assert!(is_reload);
                    assert_eq!(content.lines, vec!["sym v2"]);
                }
                other => panic!("expected symlink reload, got {other:?}"),
            }
            backend.close_tab(2);
            assert_eq!(backend.watched_dir_count(), 1);
        }

        backend.close_tab(1);
        assert_eq!(backend.watched_dir_count(), 0);
    }

    #[test]
    fn f11_compute_git_diff_handles_staged_unstaged_untracked_and_non_git() {
        let non_git = TempDirGuard::new("non_git_diff");
        let plain_file = non_git.path.join("plain.rs");
        fs::write(&plain_file, "fn main() {}\n").unwrap();
        assert!(compute_git_diff(&plain_file).is_none());

        let repo = TempDirGuard::new("git_diff");
        let run_git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo.path)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test User"]);

        let tracked = repo.path.join("lib.rs");
        fs::write(&tracked, "line1\nline2\nline3\n").unwrap();
        run_git(&["add", "lib.rs"]);
        run_git(&["commit", "-m", "initial"]);

        // Clean tracked file -> None.
        assert!(compute_git_diff(&tracked).is_none());

        // Untracked file -> `is_untracked == true` with ZERO spurious diff hunks!
        let untracked = repo.path.join("scratch.rs");
        fs::write(&untracked, "fn new_untracked() {}\n").unwrap();
        let u_diff = compute_git_diff(&untracked).expect("untracked git status");
        assert!(u_diff.is_untracked);
        assert!(u_diff.hunks.is_empty());

        // Unstaged modification.
        fs::write(&tracked, "line1\nline2_edited\nline3\nline4_added\n").unwrap();
        let m_diff = compute_git_diff(&tracked).expect("unstaged diff");
        assert!(!m_diff.is_untracked);
        assert!(m_diff.has_unstaged);
        assert!(!m_diff.hunks.is_empty());
        assert_eq!(
            m_diff.line_marks.get(&2),
            Some(&DiffGutterKind::UnstagedModified)
        );
        assert_eq!(
            m_diff.line_marks.get(&4),
            Some(&DiffGutterKind::UnstagedAdded)
        );

        // Staged modification.
        run_git(&["add", "lib.rs"]);
        let s_diff = compute_git_diff(&tracked).expect("staged diff");
        assert!(s_diff.has_staged);
        assert!(!s_diff.has_unstaged);
        assert_eq!(
            s_diff.line_marks.get(&2),
            Some(&DiffGutterKind::StagedModified)
        );
    }

    #[test]
    fn f13_markdown_loader_extracts_inline_local_images() {
        let tmp = TempDirGuard::new("md_inline_img");
        let img_path = tmp.path.join("diagram.png");
        let img = RgbaImage::from_pixel(24, 12, Rgba([40, 180, 90, 255]));
        DynamicImage::ImageRgba8(img)
            .save_with_format(&img_path, ImageFormat::Png)
            .unwrap();

        let md_path = tmp.path.join("notes.md");
        fs::write(
            &md_path,
            "# Notes\n\n![Diag](diagram.png)\n![Miss](nope.png)\n",
        )
        .unwrap();

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local(10, &md_path, MediaKind::Text);
        match wait_for_event(&mut backend, Duration::from_secs(3)).expect("md load") {
            MediaEvent::TextLoaded { content, .. } => {
                assert_eq!(content.inline_images.len(), 1);
                assert_eq!(content.inline_images[0].src, "diagram.png");
                assert_eq!(content.inline_images[0].width, 24);
                assert_eq!(content.inline_images[0].height, 12);
            }
            other => panic!("expected TextLoaded, got {other:?}"),
        }
        backend.close_tab(10);
    }

    #[test]
    fn f14_audio_probe_96_peaks_and_empty_corrupt_safety() {
        let tmp = TempDirGuard::new("audio_probe");
        let empty_wav = tmp.path.join("empty.wav");
        fs::write(&empty_wav, b"").unwrap();
        let err_empty = probe_audio_metadata_and_peaks(&empty_wav, None).unwrap_err();
        assert!(err_empty.contains("empty"));

        let corrupt_wav = tmp.path.join("corrupt.wav");
        fs::write(&corrupt_wav, b"NOT_A_WAV_FILE").unwrap();
        assert!(probe_audio_metadata_and_peaks(&corrupt_wav, None).is_err());

        if !ffmpeg_available() || !ffprobe_available() {
            return;
        }
        let wav_path = tmp.path.join("tone.wav");
        let status = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.4",
            ])
            .arg(&wav_path)
            .status()
            .expect("generate wav");
        assert!(status.success());

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local(20, &wav_path, MediaKind::Audio);
        match wait_for_event(&mut backend, Duration::from_secs(5)).expect("audio loaded") {
            MediaEvent::AudioLoaded {
                tab_id,
                metadata,
                state,
            } => {
                assert_eq!(tab_id, 20);
                assert_eq!(metadata.waveform_peaks.len(), 96);
                assert!(metadata.waveform_peaks.iter().any(|&p| p > 0.1));
                assert!(metadata.duration_secs > 0.2);
                assert!(!state.playing);
            }
            other => panic!("expected AudioLoaded, got {other:?}"),
        }
        backend.close_tab(20);
    }

    #[test]
    fn f14_pdf_2_page_distinct_pixels_and_empty_corrupt_safety() {
        let tmp = TempDirGuard::new("pdf_probe");
        let empty_pdf = tmp.path.join("empty.pdf");
        fs::write(&empty_pdf, b"").unwrap();
        assert!(load_pdf_document_page(&empty_pdf, None, 1).is_err());

        let corrupt_pdf = tmp.path.join("corrupt.pdf");
        fs::write(&corrupt_pdf, b"plain text pretending to be pdf").unwrap();
        let err = load_pdf_document_page(&corrupt_pdf, None, 1).unwrap_err();
        assert!(err.contains("%PDF-"));

        if Command::new("pdfinfo").arg("-v").output().is_err()
            || Command::new("pdftoppm").arg("-v").output().is_err()
        {
            return;
        }

        let pdf_path = tmp.path.join("sample.pdf");
        fs::write(&pdf_path, build_two_page_test_pdf()).unwrap();

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local_at(30, &pdf_path, MediaKind::Pdf, Some(2));
        let frame2 = match wait_for_event(&mut backend, Duration::from_secs(5)).expect("pdf p2") {
            MediaEvent::PdfLoaded {
                tab_id,
                metadata,
                page_frame,
                ..
            } => {
                assert_eq!(tab_id, 30);
                assert_eq!(metadata.page_count, 2);
                assert_eq!(metadata.current_page, 2);
                page_frame.expect("rasterized page 2 frame")
            }
            other => panic!("expected PdfLoaded, got {other:?}"),
        };

        assert!(backend.pdf_goto_page(30, 1));
        let frame1 = match wait_for_event(&mut backend, Duration::from_secs(5)).expect("pdf p1") {
            MediaEvent::PdfPageLoaded {
                metadata,
                page_frame,
                ..
            } => {
                assert_eq!(metadata.current_page, 1);
                page_frame.expect("rasterized page 1 frame")
            }
            other => panic!("expected PdfPageLoaded, got {other:?}"),
        };
        assert_ne!(frame1.rgba, frame2.rgba);
        backend.close_tab(30);
    }

    #[test]
    fn f13_markdown_loader_handles_titles_parens_tildes_and_lists() {
        let tmp = TempDirGuard::new("md_inline_r2");
        for name in ["img(1).png", "titled.png", "inlist.png", "inquote.png"] {
            let p = tmp.path.join(name);
            let img = RgbaImage::from_pixel(16, 12, Rgba([40, 140, 220, 255]));
            DynamicImage::ImageRgba8(img)
                .save_with_format(&p, ImageFormat::Png)
                .unwrap();
        }
        let md_path = tmp.path.join("r2.md");
        fs::write(
            &md_path,
            "\
![Paren](img(1).png)
![Titled](titled.png \"Blue Title\")
- List item with ![InList](inlist.png)
> Quote with ![InQuote](inquote.png)

~~~md
![Ignored](img(1).png)
~~~
",
        )
        .unwrap();

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local(11, &md_path, MediaKind::Text);
        match wait_for_event(&mut backend, Duration::from_secs(3)).expect("md r2 load") {
            MediaEvent::TextLoaded { content, .. } => {
                let srcs: Vec<&str> = content
                    .inline_images
                    .iter()
                    .map(|i| i.src.as_str())
                    .collect();
                assert_eq!(
                    srcs,
                    vec!["img(1).png", "titled.png", "inlist.png", "inquote.png"]
                );
            }
            other => panic!("expected TextLoaded, got {other:?}"),
        }
        backend.close_tab(11);
    }

    #[test]
    fn f10_delete_recreate_gap_emits_reload_error_and_recovers() {
        let tmp = TempDirGuard::new("notify_delete_recreate");
        let file_p = tmp.path.join("ephemeral.rs");
        fs::write(&file_p, "fn original() {}").unwrap();

        let mut backend = MediaViewerBackend::new();
        backend.request_load_local(42, &file_p, MediaKind::Text);
        match wait_for_event(&mut backend, Duration::from_secs(3)).expect("initial load") {
            MediaEvent::TextLoaded { is_reload, .. } => assert!(!is_reload),
            other => panic!("expected TextLoaded, got {other:?}"),
        }

        // Delete file and wait past the 60ms debounce so a reload LoadError fires.
        fs::remove_file(&file_p).unwrap();
        match wait_for_event(&mut backend, Duration::from_secs(3)).expect("reload error on delete")
        {
            MediaEvent::LoadError {
                tab_id, is_reload, ..
            } => {
                assert_eq!(tab_id, 42);
                assert!(is_reload);
            }
            other => panic!("expected LoadError(is_reload=true), got {other:?}"),
        }

        // Recreate file: watch remains active and delivers TextLoaded { is_reload: true }.
        fs::write(&file_p, "fn recreated() {}").unwrap();
        match wait_for_event(&mut backend, Duration::from_secs(3)).expect("reload after recreate") {
            MediaEvent::TextLoaded {
                tab_id,
                content,
                is_reload,
            } => {
                assert_eq!(tab_id, 42);
                assert!(is_reload);
                assert_eq!(content.lines, vec!["fn recreated() {}"]);
            }
            other => panic!("expected TextLoaded after recreate, got {other:?}"),
        }
        backend.close_tab(42);
    }

    #[test]
    fn playback_fsm_prevents_audio_when_muted_or_stopped_orphan_ffmpeg_and_seek_rewind() {
        use playback_fsm::{PlaybackConcurrencyModel, WorkerPhase};

        // Scenario A: Mute during audio spawn + unmute after worker EOF exit.
        let mut model_a = PlaybackConcurrencyModel::new_with_trace();
        assert!(model_a.worker_begin_audio_spawn());
        assert!(model_a.ui_mute());
        assert!(model_a.worker_store_audio());
        assert!(!model_a.audio_running());
        assert_eq!(model_a.worker_phase(), WorkerPhase::SpawningFfmpeg);
        assert!(model_a.worker_store_ffmpeg());
        assert!(model_a.ffmpeg_running());
        assert!(model_a.worker_exit());
        assert_eq!(model_a.worker_phase(), WorkerPhase::Exited);
        assert!(model_a.ui_unmute());
        assert!(
            !model_a.audio_running(),
            "unmute after worker EOF exit must never start audio"
        );
        assert!(!model_a.has_safety_violation());
        assert!(!model_a.to_jsonl().is_empty());

        // Scenario B: Stop during ffmpeg spawn discards ffmpeg and exits cleanly.
        let mut model_b = PlaybackConcurrencyModel::new_with_trace();
        assert!(model_b.worker_begin_audio_spawn());
        assert!(model_b.worker_store_audio());
        assert!(model_b.audio_running());
        assert!(model_b.ui_stop());
        assert!(!model_b.audio_running());
        assert!(model_b.worker_store_ffmpeg());
        assert!(!model_b.ffmpeg_running());
        assert!(!model_b.audio_running());
        assert_eq!(model_b.worker_phase(), WorkerPhase::Exited);
        assert!(!model_b.has_safety_violation());

        // Scenario C: Out-of-order paused seeks never rewind displayed position.
        let mut model_c = PlaybackConcurrencyModel::new_with_trace();
        assert_eq!(model_c.ui_paused_seek(), 1);
        assert_eq!(model_c.ui_paused_seek(), 2);
        assert!(model_c.seek_worker_complete(2));
        assert_eq!(model_c.applied_pos(), 2);
        assert!(model_c.seek_worker_complete(1));
        assert_eq!(model_c.applied_pos(), 2);
        assert!(!model_c.has_safety_violation());
    }

    #[test]
    fn backend_discards_out_of_order_paused_video_seek_frames() {
        let mut backend = MediaViewerBackend::new();
        let tab_id = 77;
        let epoch = backend.reset_tab_epoch(tab_id);
        let meta = VideoMetadata {
            display_path: "/tmp/demo.mp4".to_owned(),
            local_path: PathBuf::from("/tmp/demo.mp4"),
            duration_secs: 10.0,
            width: 16,
            height: 16,
            render_width: 16,
            render_height: 16,
            fps: 30.0,
            video_codec: "H.264".to_owned(),
            has_audio: false,
            file_size_bytes: 1024,
        };
        let mut vstate = VideoTabState::new(meta);
        let _seq1 = vstate.bump_seek_seq();
        let seq2 = vstate.bump_seek_seq();
        vstate.transport = VideoTransport::Paused {
            position_secs: 5.0,
            seek_seq: seq2,
        };
        if let Some(entry) = backend.tabs.get_mut(&tab_id) {
            entry.media = TabMedia::Video(vstate);
        }

        let dummy_frame = RgbaFrame {
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        };
        // Send stale seek #1 and current seek #2, plus another stale #1 after #2.
        backend
            .tx
            .send(WorkerResult::VideoSeekFrame {
                tab_id,
                epoch,
                seek_seq: 1,
                position_secs: 1.0,
                frame: dummy_frame.clone(),
            })
            .expect("send stale seek");
        backend
            .tx
            .send(WorkerResult::VideoSeekFrame {
                tab_id,
                epoch,
                seek_seq: seq2,
                position_secs: 5.0,
                frame: dummy_frame.clone(),
            })
            .expect("send current seek");
        backend
            .tx
            .send(WorkerResult::VideoSeekFrame {
                tab_id,
                epoch,
                seek_seq: 1,
                position_secs: 1.0,
                frame: dummy_frame,
            })
            .expect("send late stale seek");

        let events = backend.poll_events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            MediaEvent::VideoFrame {
                position_secs,
                state,
                ..
            } => {
                assert!((position_secs - 5.0).abs() < 1e-6);
                assert!(!state.playing);
                assert!((state.position_secs - 5.0).abs() < 1e-6);
            }
            other => panic!("expected single current VideoFrame, got {other:?}"),
        }
    }

    #[test]
    fn backend_discards_out_of_order_pdf_page_renders_and_stale_page_errors() {
        let mut backend = MediaViewerBackend::new();
        let tab_id = 88;
        let epoch = backend.reset_tab_epoch(tab_id);
        if let Some(entry) = backend.tabs.get_mut(&tab_id) {
            entry.media = TabMedia::Pdf(PdfTabState {
                display_path: "/tmp/doc.pdf".to_owned(),
                local_path: PathBuf::from("/tmp/doc.pdf"),
                page_count: 5,
                current_page: 3,
                page_req_seq: 2,
            });
        }

        let mk_meta = |page: usize| PdfMetadata {
            display_path: "/tmp/doc.pdf".to_owned(),
            local_path: PathBuf::from("/tmp/doc.pdf"),
            page_count: 5,
            current_page: page,
            page_width: 100,
            page_height: 100,
            file_size_bytes: 512,
            page_text: None,
            fallback_notice: None,
        };

        backend
            .tx
            .send(WorkerResult::PdfPageRendered {
                tab_id,
                epoch,
                page_req_seq: 1,
                metadata: mk_meta(2),
                page_frame: None,
            })
            .expect("send stale pdf page");
        backend
            .tx
            .send(WorkerResult::Error {
                tab_id,
                epoch,
                page_req_seq: Some(1),
                error: "stale page error".to_owned(),
                is_reload: false,
            })
            .expect("send stale pdf error");
        backend
            .tx
            .send(WorkerResult::PdfPageRendered {
                tab_id,
                epoch,
                page_req_seq: 2,
                metadata: mk_meta(3),
                page_frame: None,
            })
            .expect("send current pdf page");

        let events = backend.poll_events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            MediaEvent::PdfPageLoaded { metadata, .. } => {
                assert_eq!(metadata.current_page, 3);
            }
            other => panic!("expected PdfPageLoaded for page 3, got {other:?}"),
        }
    }

    #[test]
    fn video_final_frame_and_ended_in_same_poll_snapshot_reports_not_playing() {
        let mut backend = MediaViewerBackend::new();
        let tab_id = 91;
        let _epoch = backend.reset_tab_epoch(tab_id);
        let meta = VideoMetadata {
            display_path: "/tmp/eof.mp4".to_owned(),
            local_path: PathBuf::from("/tmp/eof.mp4"),
            duration_secs: 2.0,
            width: 4,
            height: 4,
            render_width: 4,
            render_height: 4,
            fps: 30.0,
            video_codec: "H.264".to_owned(),
            has_audio: false,
            file_size_bytes: 256,
        };

        let control = Arc::new((Mutex::new(LivePlaybackControl::new(true)), Condvar::new()));
        let slot = Arc::new(Mutex::new(VideoFrameSlot {
            latest_frame: Some((
                RgbaFrame {
                    width: 4,
                    height: 4,
                    rgba: vec![42; 64],
                },
                1.95,
            )),
            next_frame_due: None,
            position_secs: 2.0,
            ended: true,
            audio_active: false,
            state_dirty: true,
        }));
        let active = ActiveVideoPlayback {
            control,
            slot,
            looping: Arc::new(AtomicBool::new(false)),
            handle: Some(thread::spawn(|| {})),
        };
        let mut vstate = VideoTabState::new(meta);
        vstate.transport = VideoTransport::Playing {
            active,
            position_secs: 1.9,
            audio_active: false,
        };
        if let Some(entry) = backend.tabs.get_mut(&tab_id) {
            entry.media = TabMedia::Video(vstate);
        }

        let events = backend.poll_events();
        assert_eq!(events.len(), 2);
        match &events[0] {
            MediaEvent::VideoFrame { state, .. } => {
                assert!(
                    !state.playing,
                    "final VideoFrame arriving with slot.ended must snapshot playing == false"
                );
            }
            other => panic!("expected VideoFrame first, got {other:?}"),
        }
        match &events[1] {
            MediaEvent::VideoStateChanged { state, .. } => {
                assert!(!state.playing);
                assert!((state.position_secs - 2.0).abs() < 1e-6);
            }
            other => panic!("expected VideoStateChanged second, got {other:?}"),
        }
        assert!(!backend.has_active_playback());
    }

    #[test]
    fn audio_zero_duration_ends_cleanly_and_set_muted_clamps_position() {
        let zero_meta = AudioMetadata {
            display_path: "/tmp/stream.ogg".to_owned(),
            local_path: PathBuf::from("/tmp/stream.ogg"),
            duration_secs: 0.0,
            codec: "opus".to_owned(),
            sample_rate_hz: Some(48_000),
            channels: Some(2),
            bitrate_kbps: None,
            file_size_bytes: 128,
            waveform_peaks: vec![0.0; 96],
            warning_banner: None,
        };
        let mut audio = AudioTabState::new(zero_meta);
        audio.transport = AudioTransport::Playing(ActiveAudioPlayback {
            player: None,
            started_at: Instant::now(),
            start_secs: 0.0,
            last_reported_pos: 0.0,
        });
        assert!(audio.tick());
        assert!(
            !audio.is_playing(),
            "zero-duration audio without running player must end instead of playing forever"
        );
        assert!(matches!(audio.transport, AudioTransport::Ended));

        // Verify `audio_set_muted` clamps playhead position to `duration_secs`.
        let mut backend = MediaViewerBackend::new();
        let tab_id = 95;
        let _epoch = backend.reset_tab_epoch(tab_id);
        let bounded_meta = AudioMetadata {
            display_path: "/tmp/bounded.wav".to_owned(),
            local_path: PathBuf::from("/tmp/bounded.wav"),
            duration_secs: 2.0,
            codec: "pcm".to_owned(),
            sample_rate_hz: Some(48_000),
            channels: Some(1),
            bitrate_kbps: None,
            file_size_bytes: 128,
            waveform_peaks: vec![0.0; 96],
            warning_banner: None,
        };
        let mut bounded = AudioTabState::new(bounded_meta);
        bounded.transport = AudioTransport::Playing(ActiveAudioPlayback {
            player: None,
            started_at: Instant::now(),
            start_secs: 5.0,
            last_reported_pos: 5.0,
        });
        if let Some(entry) = backend.tabs.get_mut(&tab_id) {
            entry.media = TabMedia::Audio(bounded);
        }
        assert!(backend.audio_set_muted(tab_id, true));
        let snap = backend.audio_state(tab_id).expect("audio state");
        assert!(snap.muted);
        assert!(snap.position_secs <= 2.0);
        backend.close_tab(tab_id);
    }

    #[test]
    fn file_watch_coordinator_never_increments_refcount_on_watch_error() {
        let tmp = TempDirGuard::new("watch_err_refcount");
        let missing_dir = tmp.path.join("does_not_exist_yet");
        let missing_file = missing_dir.join("a.txt");

        let mut coord = FileWatchCoordinator::new(None);
        coord.watch_tab(
            1,
            &missing_file,
            missing_file.display().to_string(),
            MediaKind::Text,
        );
        assert_eq!(
            coord.watched_dir_count(),
            0,
            "failed watcher.watch() must never increment dir_refcounts"
        );

        fs::create_dir_all(&missing_dir).expect("create dir");
        let real_file = missing_dir.join("b.txt");
        fs::write(&real_file, "ok").expect("write real file");
        coord.watch_tab(
            2,
            &real_file,
            real_file.display().to_string(),
            MediaKind::Text,
        );
        assert_eq!(coord.watched_dir_count(), 1);

        // Unwatching tab 1 (whose watch failed) must NOT decrement tab 2's refcount!
        coord.unwatch_tab(1);
        assert_eq!(coord.watched_dir_count(), 1);

        coord.unwatch_tab(2);
        assert_eq!(coord.watched_dir_count(), 0);
    }
}
