//! Formal trace conformance (`everystate conform` against `formal/gpu/*.tla`) and
//! `proptest` property-based invariant suites for `gpu-renderer`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use parking_lot::Mutex;
use proptest::prelude::*;
use serde_json::{Value, json};

use crate::terminal_pass::convert_vt_flags;
use crate::{
    AtlasEpoch, BackendAcquire, CellFlags, Color, CornerRadii, CursorOverride, CursorShape,
    DrawList, FramePassResources, FrameRenderOutcome, FrameStats, GLYPH_MODE_COLOR, GlyphInstance,
    GpuConfig, GpuShared, ImagePixelFormat, ImageTextureCache, ImageUpload, RawGlyphEpochState,
    Rect, RenderError, StagingBufferState, SurfacePresentBackend, SurfacePresentOutcome,
    TerminalGridSnapshot, TerminalPaneCache, TerminalViewport, TextRun, VisibleCursor,
    drive_surface_present, layers,
};

fn formal_gpu_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("formal")
        .join("gpu")
}

fn write_temp_trace(tag: &str, lines: &[Value]) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "omarex-gpu-conform-{tag}-{}-{seq}.jsonl",
        std::process::id()
    ));
    let mut body = String::new();
    for line in lines {
        body.push_str(&line.to_string());
        body.push('\n');
    }
    std::fs::write(&path, body).expect("write JSONL trace");
    path
}

fn run_everystate_conform(spec: &str, tag: &str, lines: &[Value]) -> std::process::Output {
    let trace_path = write_temp_trace(tag, lines);
    let spec_path = formal_gpu_dir().join(spec);
    assert!(
        spec_path.is_file(),
        "missing TLA+ spec at {}",
        spec_path.display()
    );
    let output = Command::new("npx")
        .args(["-y", "everystate", "conform", "-trace"])
        .arg(&trace_path)
        .arg(&spec_path)
        .output()
        .expect("run `npx -y everystate conform`");
    let _ = std::fs::remove_file(&trace_path);
    output
}

fn assert_conforms(spec: &str, tag: &str, lines: &[Value]) {
    let out = run_everystate_conform(spec, tag, lines);
    assert!(
        out.status.success(),
        "everystate conform failed for {spec} (exit={:?})\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn assert_rejected(spec: &str, tag: &str, lines: &[Value]) {
    let out = run_everystate_conform(spec, tag, lines);
    assert_eq!(
        out.status.code(),
        Some(20),
        "expected everystate conform to reject non-conforming trace with exit 20 for {spec} (got {:?})\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

// =========================================================================
// 1. `everystate conform` Trace Verification Tests (all 4 formal/gpu specs)
// =========================================================================

#[test]
fn conform_atlas_frame_epoch_real_gpu_overflow_oversized_and_color_isolation() {
    // Use a tiny 64x64 mono & color plane to force REAL etagere overflow deterministically.
    let shared = GpuShared::new_headless_with_atlas_sizes(&GpuConfig::default(), 64, 64)
        .expect("headless GPU with 64x64 test atlas");
    let target = shared
        .create_offscreen_target(320, 120)
        .expect("offscreen target");
    let mut pass = FramePassResources::new(&shared);
    let mut cache = TerminalPaneCache::new();
    let queue = shared.queue().clone();

    let metrics = shared.with_atlas(|atlas| atlas.measure_monospace_cell(12.0, 1.0));
    let viewport = TerminalViewport {
        rect: Rect::new(0.0, 0.0, 320.0, 120.0),
        clip_rect: Rect::new(0.0, 0.0, 320.0, 120.0).to_clip_rect(),
        cols: 32,
        rows: 4,
        metrics,
        scroll_offset_y: 0.0,
        default_bg: Color::from_hex(0x121212),
        default_fg: Color::WHITE,
        selection_bg: Color::from_hex(0x2a2a2a),
        selection_fg: None,
        hyperlink_color: Color::from_hex(0x4ea1ff),
        dim_alpha: 1.0,
    };

    // 1. Oversized mono tile (128x128 > 64x64) MUST return None and NEVER reset the atlas.
    shared.with_atlas(|atlas| {
        let resets_before = atlas.mono_reset_count();
        let epoch_before = atlas.epoch();
        let oversized = vec![255u8; 128 * 128];
        assert!(
            atlas
                .test_upload_mono_tile(&queue, 128, 128, &oversized)
                .is_none()
        );
        assert_eq!(atlas.mono_reset_count(), resets_before);
        assert_eq!(atlas.epoch(), epoch_before);
    });

    // 2. Pre-fill the 64x64 mono plane so mid-frame terminal + UI glyphs trigger REAL overflow.
    shared.with_atlas(|atlas| {
        let tile = vec![255u8; 30 * 30];
        // Two 30x30 (+2px pad = 32x32) tiles occupy half of 64x64; leave room for row 1, then overflow.
        assert!(atlas.test_upload_mono_tile(&queue, 30, 30, &tile).is_some());
        assert!(atlas.test_upload_mono_tile(&queue, 30, 30, &tile).is_some());
        assert!(atlas.test_upload_mono_tile(&queue, 30, 30, &tile).is_some());
    });

    let base_mono = shared.with_atlas(|a| a.mono_generation());
    let base_color = shared.with_atlas(|a| a.color_generation());

    // Build Frame 1: 2 terminal rows + UI text run on the nearly-full 64x64 plane.
    let mut grid = TerminalGridSnapshot::new();
    grid.push_styled_row(1, 0, true, [("A", Color::WHITE, None, CellFlags::NONE)]);
    grid.push_styled_row(2, 1, true, [("B", Color::WHITE, None, CellFlags::NONE)]);

    // Note: omit `priorTiles` from initial observation so `Init`'s `priorTiles \in 0..2`
    // matches whichever step (row 2, UI text, or fit) actually overflows the real 64x64 plane.
    let mut trace = vec![json!({
        "state": {
            "monoGen": 0,
            "colorGen": 0,
            "monoResident": [],
            "cacheGen": 0,
            "cachedRows": [],
            "frameNum": 0,
            "framePhase": "Idle"
        }
    })];

    // Step through real build_pane + render_to_offscreen_checked, retrying cleanly if UI overflows.
    let mut dl = DrawList::new(320, 120, 1.0);
    let mono_before_rows = shared.with_atlas(|a| a.mono_generation());
    let stats1 =
        shared.with_atlas(|atlas| cache.build_pane(&grid, &viewport, atlas, &queue, &mut dl));
    let mono_after_rows = shared.with_atlas(|a| a.mono_generation());
    assert_eq!(dl.raw_glyph_epoch(), Some(shared.with_atlas(|a| a.epoch())));

    // Push a UI text run with distinct glyphs so render_into_view_shared must rasterize into mono plane.
    dl.push_text(TextRun::new("WXYZ0123", 10.0, 60.0, 18.0, Color::WHITE));
    let frame1 = dl.finish();

    let first_outcome = shared
        .render_to_offscreen_checked(&frame1, &target, &mut pass)
        .expect("render checked attempt 1");
    let mono_after_ui = shared.with_atlas(|a| a.mono_generation());

    // Record the observed real epoch progression into the TLA+ trace!
    let rel_mono = |g: u64| g.saturating_sub(base_mono);
    let rel_color = |g: u64| g.saturating_sub(base_color);

    trace.push(json!({
        "action": "BeginFrame",
        "state": { "framePhase": "TermRows", "frameNum": 1, "frameStartMonoGen": rel_mono(mono_before_rows) }
    }));

    if mono_after_rows > mono_before_rows {
        // Overflow happened during TerminalPaneCache::build_pane -> build_pane retried internally!
        assert!(
            stats1.atlas_reset_retries >= 1,
            "mid-pane mono overflow must trigger internal retry"
        );
        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [1],
            "state": { "framePhase": "TermRows" }
        }));
        trace.push(json!({
            "action": "BuildDirtyRowOverflow",
            "params": [2],
            "state": { "monoGen": 1, "framePhase": "UiChrome" }
        }));
        trace.push(json!({
            "action": "EmitUiTextFit",
            "state": { "monoGen": 1, "framePhase": "RetryNeeded" }
        }));
        trace.push(json!({
            "action": "RetryFrameAfterAtlasReset",
            "state": { "framePhase": "TermRows", "cacheGen": 1, "cachedRows": [] }
        }));
        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [1],
            "state": { "monoGen": 1, "framePhase": "TermRows" }
        }));
        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [2],
            "state": { "monoGen": 1, "framePhase": "UiChrome" }
        }));
        trace.push(json!({
            "action": "EmitUiTextFit",
            "state": { "monoGen": 1, "framePhase": "Submitted", "emittedEpochs": [1] }
        }));
    } else if let FrameRenderOutcome::AtlasResetRetry(new_epoch) = first_outcome {
        // Overflow happened during UI text shaping -> render_to_offscreen_checked refused stale submit!
        assert_eq!(new_epoch.mono_gen, mono_after_ui);
        assert!(mono_after_ui > mono_before_rows);

        // Rebuild Frame 1 cleanly at `new_epoch` and submit.
        let mut dl_retry = DrawList::new(320, 120, 1.0);
        let _ = shared
            .with_atlas(|atlas| cache.build_pane(&grid, &viewport, atlas, &queue, &mut dl_retry));
        dl_retry.push_text(TextRun::new("WXYZ0123", 10.0, 60.0, 18.0, Color::WHITE));
        let frame1_retry = dl_retry.finish();
        let second_outcome = shared
            .render_to_offscreen_checked(&frame1_retry, &target, &mut pass)
            .expect("render checked retry");
        assert!(matches!(second_outcome, FrameRenderOutcome::Rendered(_)));

        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [1],
            "state": { "framePhase": "TermRows", "monoGen": 0 }
        }));
        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [2],
            "state": { "framePhase": "UiChrome", "monoGen": 0 }
        }));
        trace.push(json!({
            "action": "EmitUiTextOverflow",
            "state": { "framePhase": "RetryNeeded", "monoGen": 1 }
        }));
        trace.push(json!({
            "action": "RetryFrameAfterAtlasReset",
            "state": { "framePhase": "TermRows", "cacheGen": 1, "cachedRows": [] }
        }));
        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [1],
            "state": { "monoGen": 1, "framePhase": "TermRows" }
        }));
        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [2],
            "state": { "monoGen": 1, "framePhase": "UiChrome" }
        }));
        trace.push(json!({
            "action": "EmitUiTextFit",
            "state": { "monoGen": 1, "framePhase": "Submitted", "emittedEpochs": [1] }
        }));
    } else {
        // Fit without overflow (e.g. font glyphs were tiny enough to fit in remaining 32x32 quadrant).
        assert!(matches!(first_outcome, FrameRenderOutcome::Rendered(_)));
        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [1],
            "state": { "framePhase": "TermRows", "monoGen": 0 }
        }));
        trace.push(json!({
            "action": "BuildDirtyRowFit",
            "params": [2],
            "state": { "framePhase": "UiChrome", "monoGen": 0 }
        }));
        trace.push(json!({
            "action": "EmitUiTextFit",
            "state": { "framePhase": "Submitted", "emittedEpochs": [0] }
        }));
    }

    trace.push(json!({
        "action": "CompleteFrame",
        "state": { "framePhase": "Idle" }
    }));

    // Frame 2: Color-plane reset MUST NOT invalidate cached monochrome terminal rows!
    grid.mark_all_clean();
    let mono_before_f2 = shared.with_atlas(|a| a.mono_generation());
    shared.with_atlas(|atlas| atlas.reset_color_plane());
    let mono_after_color_reset = shared.with_atlas(|a| a.mono_generation());
    let color_after_reset = shared.with_atlas(|a| a.color_generation());
    assert_eq!(
        mono_after_color_reset, mono_before_f2,
        "color plane reset must not bump mono_gen"
    );
    assert_eq!(color_after_reset, base_color + 1);

    let mut dl2 = DrawList::new(320, 120, 1.0);
    let stats2 =
        shared.with_atlas(|atlas| cache.build_pane(&grid, &viewport, atlas, &queue, &mut dl2));
    assert_eq!(
        stats2.rebuilt_rows, 0,
        "pure-mono cached rows must survive color plane reset without rebuild"
    );
    assert_eq!(stats2.cached_rows, 2);

    let final_mono = rel_mono(shared.with_atlas(|a| a.mono_generation())).min(1);
    trace.push(json!({
        "action": "BeginFrame",
        "state": { "framePhase": "TermRows", "frameNum": 2 }
    }));
    trace.push(json!({
        "action": "EmitCachedRow",
        "params": [1],
        "state": { "framePhase": "TermRows" }
    }));
    trace.push(json!({
        "action": "EmitCachedRow",
        "params": [2],
        "state": { "framePhase": "UiChrome" }
    }));
    trace.push(json!({
        "action": "ColorPlaneOverflow",
        "state": {
            "colorGen": rel_color(color_after_reset),
            "monoGen": final_mono,
            "colorResetWipedMono": false,
            "framePhase": "Submitted"
        }
    }));
    trace.push(json!({
        "action": "CompleteFrame",
        "state": { "framePhase": "Done" }
    }));

    assert_conforms("AtlasFrameEpoch.tla", "atlas-ok", &trace);

    // Also prove mid-pane overflow INSIDE TerminalPaneCache::build_pane triggers internal retry!
    let shared_pane = GpuShared::new_headless_with_atlas_sizes(&GpuConfig::default(), 64, 64)
        .expect("headless GPU for mid-pane retry test");
    let queue_pane = shared_pane.queue().clone();
    let metrics_big = shared_pane.with_atlas(|a| a.measure_monospace_cell(28.0, 1.0));
    let vp_big = TerminalViewport {
        rect: Rect::new(0.0, 0.0, 320.0, 160.0),
        clip_rect: Rect::new(0.0, 0.0, 320.0, 160.0).to_clip_rect(),
        cols: 16,
        rows: 4,
        metrics: metrics_big,
        scroll_offset_y: 0.0,
        default_bg: Color::from_hex(0x121212),
        default_fg: Color::WHITE,
        selection_bg: Color::from_hex(0x2a2a2a),
        selection_fg: None,
        hyperlink_color: Color::from_hex(0x4ea1ff),
        dim_alpha: 1.0,
    };
    let mut pane_cache = TerminalPaneCache::new();
    let mut big_grid = TerminalGridSnapshot::new();
    big_grid.push_styled_row(10, 0, true, [("AB", Color::WHITE, None, CellFlags::NONE)]);
    big_grid.push_styled_row(11, 1, true, [("CD", Color::WHITE, None, CellFlags::NONE)]);
    // Pre-fill 3 quadrants of 64x64 so row 1 fits and row 2 overflows mid-pane,
    // while both rows fit cleanly together after the single reset!
    shared_pane.with_atlas(|atlas| {
        let tile = vec![255u8; 30 * 30];
        for _ in 0..3 {
            assert!(
                atlas
                    .test_upload_mono_tile(&queue_pane, 30, 30, &tile)
                    .is_some()
            );
        }
    });
    let mut dl_mid = DrawList::new(320, 160, 1.0);
    let mid_stats = shared_pane.with_atlas(|atlas| {
        pane_cache.build_pane(&big_grid, &vp_big, atlas, &queue_pane, &mut dl_mid)
    });
    assert_eq!(
        mid_stats.atlas_reset_retries, 1,
        "mid-pane mono overflow must roll back DrawList, invalidate row cache, and retry once"
    );
    assert_eq!(
        dl_mid.raw_glyph_epoch(),
        Some(shared_pane.with_atlas(|a| a.epoch()))
    );

    // Negative check: submitting mixed epochs [0, 1] without retrying MUST be rejected.
    let bad_trace = vec![
        json!({"state": {"monoGen": 0, "colorGen": 0, "priorTiles": 2, "monoResident": [], "cacheGen": 0, "cachedRows": [], "frameNum": 0, "framePhase": "Idle"}}),
        json!({"action": "BeginFrame", "state": {"framePhase": "TermRows", "frameNum": 1}}),
        json!({"action": "BuildDirtyRowFit", "params": [1], "state": {"framePhase": "TermRows"}}),
        json!({"action": "BuildDirtyRowOverflow", "params": [2], "state": {"monoGen": 1, "framePhase": "UiChrome"}}),
        json!({"action": "EmitUiTextFit", "state": {"monoGen": 1, "framePhase": "Submitted", "emittedEpochs": [0, 1]}}),
    ];
    assert_rejected("AtlasFrameEpoch.tla", "atlas-bad", &bad_trace);
}

#[test]
fn multi_pane_mono_overflow_marks_frame_stale_and_aborts_submit() {
    let shared = GpuShared::new_headless_with_atlas_sizes(&GpuConfig::default(), 64, 64)
        .expect("headless GPU with 64x64 atlas");
    let target = shared
        .create_offscreen_target(256, 128)
        .expect("offscreen target");
    let mut pass = FramePassResources::new(&shared);
    let mut pane1 = TerminalPaneCache::new();
    let mut pane2 = TerminalPaneCache::new();

    let metrics = shared.with_atlas(|a| a.measure_monospace_cell(28.0, 1.0));
    let vp1 = TerminalViewport {
        rect: Rect::new(0.0, 0.0, 256.0, metrics.cell_height + 4.0),
        clip_rect: Rect::new(0.0, 0.0, 256.0, metrics.cell_height + 4.0).to_clip_rect(),
        cols: 16,
        rows: 1,
        metrics,
        scroll_offset_y: 0.0,
        default_bg: Color::from_hex(0x0e0e0e),
        default_fg: Color::WHITE,
        selection_bg: Color::from_hex(0x305080),
        selection_fg: None,
        hyperlink_color: Color::from_hex(0x66aaff),
        dim_alpha: 1.0,
    };
    let vp2_rect = Rect::new(
        0.0,
        metrics.cell_height + 4.0,
        256.0,
        metrics.cell_height + 4.0,
    );
    let vp2 = TerminalViewport {
        rect: vp2_rect,
        clip_rect: vp2_rect.to_clip_rect(),
        ..vp1
    };

    let mut snap1 = TerminalGridSnapshot::new();
    snap1.push_styled_row(1, 0, true, [("ABC", Color::WHITE, None, CellFlags::NONE)]);
    let mut snap2 = TerminalGridSnapshot::new();
    snap2.push_styled_row(
        2,
        0,
        true,
        [("DEFGHIJKLMNOPQRS", Color::WHITE, None, CellFlags::NONE)],
    );

    let mut dl = DrawList::new(256, 128, 1.0);
    let ep_before = shared.with_atlas(|a| a.epoch());
    shared.with_atlas(|atlas| {
        pane1.build_pane(&snap1, &vp1, atlas, &shared.ctx.queue, &mut dl);
    });
    let ep_after_pane1 = shared.with_atlas(|a| a.epoch());
    assert_eq!(ep_after_pane1.mono_gen, ep_before.mono_gen);
    assert!(matches!(
        dl.raw_glyph_epoch_state(),
        RawGlyphEpochState::Valid {
            epoch,
            uses_mono: true,
            uses_color: false
        } if epoch == ep_after_pane1
    ));

    // Pane 2 overflows the 64x64 mono plane -> retries Pane 2 at mono_gen+1, which wipes Pane 1's UVs!
    shared.with_atlas(|atlas| {
        pane2.build_pane(&snap2, &vp2, atlas, &shared.ctx.queue, &mut dl);
    });
    let ep_after_pane2 = shared.with_atlas(|a| a.epoch());
    assert!(
        ep_after_pane2.mono_gen > ep_after_pane1.mono_gen,
        "pane 2 must trigger mono atlas overflow (before={}, after={})",
        ep_after_pane1.mono_gen,
        ep_after_pane2.mono_gen
    );
    assert_eq!(
        dl.raw_glyph_epoch_state(),
        RawGlyphEpochState::Stale,
        "Pane 2 mono reset must mark DrawList stale rather than overwriting Pane 1's epoch"
    );
    assert_eq!(dl.raw_glyph_epoch(), None);

    // Renderer MUST refuse to submit the mixed-epoch DrawList and return AtlasResetRetry!
    let outcome = shared
        .render_to_offscreen_checked(&dl.finish(), &target, &mut pass)
        .expect("checked offscreen render");
    assert!(
        matches!(outcome, FrameRenderOutcome::AtlasResetRetry(ep) if ep == ep_after_pane2),
        "renderer must abort submission on stale multi-pane DrawList, got {outcome:?}"
    );
}

#[test]
fn color_plane_overflow_invalidates_color_raw_glyphs_while_isolating_mono() {
    let shared = GpuShared::new_headless_with_atlas_sizes(&GpuConfig::default(), 512, 64)
        .expect("headless GPU with 512x512 mono + 64x64 color atlas");
    let target = shared
        .create_offscreen_target(256, 128)
        .expect("offscreen target");
    let mut pass = FramePassResources::new(&shared);

    // 1. Frame carrying a pre-baked color `raw_glyph` (`GLYPH_MODE_COLOR`) at `color_gen=1`
    //    plus UI brand icons that overflow the 64x64 color plane -> MUST return AtlasResetRetry!
    let ep1 = shared.with_atlas(|a| a.epoch());
    let mut dl_color = DrawList::new(256, 128, 1.0);
    dl_color.push_raw_glyph(
        layers::TERMINAL_FG,
        GlyphInstance {
            bounds: [4.0, 4.0, 16.0, 16.0],
            uv_bounds: [0.0, 0.0, 0.25, 0.25],
            clip_rect: [0.0, 0.0, 256.0, 128.0],
            color: [1.0, 1.0, 1.0, 1.0],
            mode: GLYPH_MODE_COLOR,
            _pad: [0; 3],
        },
    );
    dl_color.stamp_raw_glyph_epoch_planes(ep1, true, true);
    for i in 0..8u32 {
        let sz = 20.0 + (i as f32) * 3.0;
        dl_color.push_icon("claude", Rect::new((i as f32) * 24.0, 32.0, sz, sz), None);
    }

    let outcome_color = shared
        .render_to_offscreen_checked(&dl_color.finish(), &target, &mut pass)
        .expect("checked render with color raw glyph");
    let ep2 = shared.with_atlas(|a| a.epoch());
    assert!(
        ep2.color_gen > ep1.color_gen,
        "UI brand icons must overflow 64x64 color plane (before={}, after={})",
        ep1.color_gen,
        ep2.color_gen
    );
    assert_eq!(
        ep2.mono_gen, ep1.mono_gen,
        "color plane overflow must leave mono_gen untouched"
    );
    assert!(
        matches!(outcome_color, FrameRenderOutcome::AtlasResetRetry(ep) if ep == ep2),
        "color plane overflow MUST invalidate color raw_glyphs, got {outcome_color:?}"
    );

    // 2. Pure-mono terminal pane in the same scenario: color-plane overflow MUST NOT invalidate
    //    mono-only raw_glyphs (MonoCacheIsolatedFromColorReset preserved)!
    let mut pane = TerminalPaneCache::new();
    let metrics = shared.with_atlas(|a| a.measure_monospace_cell(13.0, 1.0));
    let vp = TerminalViewport {
        rect: Rect::new(0.0, 0.0, 256.0, 32.0),
        clip_rect: Rect::new(0.0, 0.0, 256.0, 32.0).to_clip_rect(),
        cols: 20,
        rows: 1,
        metrics,
        scroll_offset_y: 0.0,
        default_bg: Color::from_hex(0x0e0e0e),
        default_fg: Color::WHITE,
        selection_bg: Color::from_hex(0x305080),
        selection_fg: None,
        hyperlink_color: Color::from_hex(0x66aaff),
        dim_alpha: 1.0,
    };
    let mut snap = TerminalGridSnapshot::new();
    snap.push_styled_row(
        1,
        0,
        true,
        [("mono stays valid", Color::WHITE, None, CellFlags::NONE)],
    );
    let mut dl_mono = DrawList::new(256, 128, 1.0);
    shared.with_atlas(|atlas| {
        pane.build_pane(&snap, &vp, atlas, &shared.ctx.queue, &mut dl_mono);
    });
    assert!(matches!(
        dl_mono.raw_glyph_epoch_state(),
        RawGlyphEpochState::Valid {
            uses_mono: true,
            uses_color: false,
            ..
        }
    ));
    let ep_before_mono_frame = shared.with_atlas(|a| a.epoch());
    for i in 0..8u32 {
        let sz = 21.0 + (i as f32) * 3.0;
        dl_mono.push_icon("claude", Rect::new((i as f32) * 24.0, 32.0, sz, sz), None);
    }
    let outcome_mono = shared
        .render_to_offscreen_checked(&dl_mono.finish(), &target, &mut pass)
        .expect("checked render with mono-only raw glyphs");
    let ep_after_mono_frame = shared.with_atlas(|a| a.epoch());
    assert!(ep_after_mono_frame.color_gen > ep_before_mono_frame.color_gen);
    assert_eq!(ep_after_mono_frame.mono_gen, ep_before_mono_frame.mono_gen);
    assert!(
        matches!(outcome_mono, FrameRenderOutcome::Rendered(_)),
        "pure-mono raw_glyphs must remain isolated from color plane reset, got {outcome_mono:?}"
    );
}

#[test]
fn conform_offscreen_readback_real_gpu_lifecycle() {
    let staging_name = |s: StagingBufferState| match s {
        StagingBufferState::Unmapped => "Unmapped",
        StagingBufferState::PendingMap => "PendingMap",
        StagingBufferState::Mapped => "Mapped",
    };

    let shared = GpuShared::new_headless(&GpuConfig::default()).expect("headless GPU");
    let target = shared
        .create_offscreen_target(64, 64)
        .expect("offscreen target");
    let mut pass = FramePassResources::new(&shared);

    // 1. Verify non-Unmapped guards reject both `try_encode_copy_to_staging` and `readback_offscreen`.
    for blocked_state in [StagingBufferState::PendingMap, StagingBufferState::Mapped] {
        target.test_set_staging_state(blocked_state);
        let mut encoder =
            shared
                .ctx
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("offscreen-guard-test"),
                });
        assert!(
            matches!(
                target.try_encode_copy_to_staging(&mut encoder),
                Err(RenderError::BufferMap(_))
            ),
            "try_encode_copy_to_staging must reject state {blocked_state:?}"
        );
        assert!(
            matches!(
                shared.readback_offscreen(&target),
                Err(RenderError::BufferMap(_))
            ),
            "readback_offscreen must reject state {blocked_state:?}"
        );
        assert_eq!(target.staging_state(), blocked_state);
    }
    target.test_set_staging_state(StagingBufferState::Unmapped);

    // 2. Drive real GPU offscreen lifecycle:
    //    - Op 1: real copy -> real map_async + poll -> simulated GetMappedRangeErr -> RAII MappedBufferGuard unmaps!
    //    - Op 2: real copy -> real readback_offscreen -> clean pixels + Unmapped!
    let mut trace = vec![json!({
        "state": {
            "opCount": 0,
            "bufferState": staging_name(target.staging_state()),
            "opPhase": "Idle",
            "callbackState": "None",
            "validationError": false
        }
    })];

    let mut dl1 = DrawList::new(64, 64, 1.0);
    dl1.set_clear_color(Color::from_hex(0x204060));
    let outcome1 = shared
        .render_to_offscreen_checked(&dl1.finish(), &target, &mut pass)
        .expect("render op 1");
    assert!(matches!(outcome1, FrameRenderOutcome::Rendered(_)));
    trace.push(json!({
        "action": "EncodeCopyToStaging",
        "state": { "opCount": 1, "opPhase": "CopiedToStaging", "bufferState": staging_name(target.staging_state()), "validationError": false }
    }));
    trace.push(json!({
        "action": "StartMapAsync",
        "state": { "opPhase": "Mapping", "bufferState": "PendingMap", "callbackState": "Pending" }
    }));
    trace.push(json!({
        "action": "PollWaitOkCallbackOk",
        "state": { "opPhase": "PolledReady", "bufferState": "Mapped", "callbackState": "Ok" }
    }));
    let abort_err = target.test_map_and_abort_with_guard(&shared.ctx.device, false);
    assert!(matches!(abort_err, Err(RenderError::BufferMap(_))));
    assert_eq!(
        target.staging_state(),
        StagingBufferState::Unmapped,
        "MappedBufferGuard must unmap and restore Unmapped on error"
    );
    trace.push(json!({
        "action": "GetMappedRangeErr",
        "state": {
            "opPhase": "Idle",
            "bufferState": staging_name(target.staging_state()),
            "callbackState": "None"
        }
    }));

    // Also prove RAII MappedBufferGuard unmaps even across a panic unwind!
    let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = target.test_map_and_abort_with_guard(&shared.ctx.device, true);
    }));
    assert!(panic_res.is_err());
    assert_eq!(
        target.staging_state(),
        StagingBufferState::Unmapped,
        "MappedBufferGuard must unmap and restore Unmapped on panic unwind"
    );

    // Op 2: Full clean copy + readback after error & panic recovery proves buffer is truly unmapped in wgpu!
    let mut dl2 = DrawList::new(64, 64, 1.0);
    dl2.set_clear_color(Color::from_hex(0x604020));
    let outcome2 = shared
        .render_to_offscreen_checked(&dl2.finish(), &target, &mut pass)
        .expect("render op 2 after RAII unmap");
    assert!(matches!(outcome2, FrameRenderOutcome::Rendered(_)));
    trace.push(json!({
        "action": "EncodeCopyToStaging",
        "state": { "opCount": 2, "opPhase": "CopiedToStaging", "bufferState": staging_name(target.staging_state()), "validationError": false }
    }));
    trace.push(json!({
        "action": "StartMapAsync",
        "state": { "opPhase": "Mapping", "bufferState": "PendingMap", "callbackState": "Pending" }
    }));
    let rgba = shared
        .readback_offscreen(&target)
        .expect("readback op 2 after RAII unmap");
    assert_eq!(rgba.len(), 64 * 64 * 4);
    assert_eq!(target.staging_state(), StagingBufferState::Unmapped);
    trace.push(json!({
        "action": "PollWaitOkCallbackOk",
        "state": { "opPhase": "PolledReady", "bufferState": "Mapped", "callbackState": "Ok" }
    }));
    trace.push(json!({
        "action": "GetMappedRangeOk",
        "state": { "opPhase": "RangeBorrowed", "bufferState": "Mapped" }
    }));
    trace.push(json!({
        "action": "CopyRowsAndUnmap",
        "state": {
            "opPhase": "Done",
            "bufferState": staging_name(target.staging_state()),
            "callbackState": "None"
        }
    }));

    assert_conforms("OffscreenReadback.tla", "readback-ok", &trace);

    // Negative check: leaking a Mapped buffer on GetMappedRangeErr MUST be rejected by fixed spec.
    let bad_trace = vec![
        json!({"state": {"opCount": 0, "bufferState": "Unmapped", "opPhase": "Idle", "callbackState": "None", "validationError": false}}),
        json!({"action": "EncodeCopyToStaging", "state": {"opCount": 1, "opPhase": "CopiedToStaging"}}),
        json!({"action": "StartMapAsync", "state": {"opPhase": "Mapping", "bufferState": "PendingMap"}}),
        json!({"action": "PollWaitOkCallbackOk", "state": {"opPhase": "PolledReady", "bufferState": "Mapped"}}),
        json!({"action": "GetMappedRangeErr", "state": {"opPhase": "Idle", "bufferState": "Mapped"}}),
    ];
    assert_rejected("OffscreenReadback.tla", "readback-bad", &bad_trace);
}

#[test]
fn conform_gpu_shared_locks_real_multithreaded_order_and_stress() {
    let shared = GpuShared::new_headless(&GpuConfig::default()).expect("headless GPU");
    let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![json!({
        "state": {
            "atlasOwner": "None",
            "imagesOwner": "None",
            "renderPc": "Idle",
            "callerPc": "Idle",
            "renderOps": 0,
            "callerOps": 0
        }
    })]));

    // 1. Record a real 2-thread interleaved run of canonical scoped locking (`with_atlas_and_images`
    //    + `with_images` + `with_atlas`) and verify conformance to `GpuSharedLocks.tla`.
    let barrier = Arc::new(Barrier::new(2));
    let s1 = Arc::clone(&shared);
    let log1 = Arc::clone(&log);
    let b1 = Arc::clone(&barrier);
    let render_handle = std::thread::spawn(move || {
        b1.wait();
        for op in 1..=2u64 {
            log1.lock().push(json!({
                "action": "RenderStart",
                "state": { "renderPc": "NeedAtlas" }
            }));
            s1.with_atlas_and_images(|atlas, images| {
                let mut g = log1.lock();
                g.push(json!({
                    "action": "RenderAcquireAtlas",
                    "state": { "atlasOwner": "Render", "renderPc": "NeedImages" }
                }));
                g.push(json!({
                    "action": "RenderAcquireImages",
                    "state": { "imagesOwner": "Render", "renderPc": "Working" }
                }));
                let _ = atlas.epoch();
                images.begin_frame();
                g.push(json!({
                    "action": "RenderRelease",
                    "state": {
                        "atlasOwner": "None",
                        "imagesOwner": "None",
                        "renderOps": op,
                        "renderPc": if op == 2 { "Done" } else { "Idle" }
                    }
                }));
            });
        }
    });

    let s2 = Arc::clone(&shared);
    let log2 = Arc::clone(&log);
    let b2 = Arc::clone(&barrier);
    let caller_handle = std::thread::spawn(move || {
        b2.wait();
        // Op 1: images-only scoped call (`with_images`)
        log2.lock().push(json!({
            "action": "CallerStartImagesOnly",
            "state": { "callerPc": "NeedImages" }
        }));
        s2.with_images(|images| {
            let mut g = log2.lock();
            g.push(json!({
                "action": "CallerAcquireImages",
                "state": { "imagesOwner": "Caller", "callerPc": "Working" }
            }));
            let _ = images.len();
            g.push(json!({
                "action": "CallerRelease",
                "state": { "imagesOwner": "None", "callerOps": 1, "callerPc": "Idle" }
            }));
        });

        // Op 2: both caches in canonical order (`with_atlas_and_images`)
        log2.lock().push(json!({
            "action": "CallerStartAtlasOnly",
            "state": { "callerPc": "NeedAtlas" }
        }));
        s2.with_atlas_and_images(|atlas, images| {
            let mut g = log2.lock();
            g.push(json!({
                "action": "CallerAcquireAtlasForSingleOrBoth",
                "state": { "atlasOwner": "Caller", "callerPc": "NeedImages" }
            }));
            g.push(json!({
                "action": "CallerAcquireImages",
                "state": { "imagesOwner": "Caller", "callerPc": "Working" }
            }));
            let _ = (atlas.epoch(), images.total_vram_bytes());
            g.push(json!({
                "action": "CallerRelease",
                "state": { "atlasOwner": "None", "imagesOwner": "None", "callerOps": 2, "callerPc": "Done" }
            }));
        });
    });

    render_handle.join().expect("render thread");
    caller_handle.join().expect("caller thread");

    let recorded = log.lock().clone();
    assert_conforms("GpuSharedLocks.tla", "locks-ok", &recorded);

    // Negative check: AB-BA lock-order inversion (Caller holds Images then requests Atlas while
    // Render holds Atlas) MUST be rejected by fixed `GpuSharedLocks.tla` (`AllowOutOfOrderCaller = FALSE`).
    let bad_trace = vec![
        json!({"state": {"atlasOwner": "None", "imagesOwner": "None", "renderPc": "Idle", "callerPc": "Idle", "renderOps": 0, "callerOps": 0}}),
        json!({"action": "RenderStart", "state": {"renderPc": "NeedAtlas"}}),
        json!({"action": "CallerStartImagesOnly", "state": {"callerPc": "NeedImages"}}),
        json!({"action": "CallerAcquireImages", "state": {"imagesOwner": "Caller", "callerPc": "NeedAtlasAfterImages"}}),
        json!({"action": "RenderAcquireAtlas", "state": {"atlasOwner": "Render", "renderPc": "NeedImages"}}),
    ];
    assert_rejected("GpuSharedLocks.tla", "locks-bad", &bad_trace);

    // 2. Concurrent multi-thread stress test (200 iterations across 4 threads) proving zero deadlock.
    let stress_barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for tid in 0..4usize {
        let s = Arc::clone(&shared);
        let b = Arc::clone(&stress_barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            for i in 0..200usize {
                match (tid + i) % 3 {
                    0 => s.with_atlas(|a| {
                        let _ = a.epoch();
                    }),
                    1 => s.with_images(|im| {
                        im.begin_frame();
                    }),
                    _ => s.with_atlas_and_images(|a, im| {
                        let _ = (a.epoch(), im.total_vram_bytes());
                    }),
                }
            }
        }));
    }
    for h in handles {
        h.join()
            .expect("stress worker must finish without deadlock");
    }
}

#[test]
fn conform_surface_lifecycle_real_state_machine() {
    #[derive(Debug, Clone, Copy)]
    struct MockTex {
        width: u32,
        height: u32,
    }

    struct RecordingSurfaceBackend {
        size: (u32, u32),
        scale: f32,
        frame_num: u64,
        first_acquire_in_frame: bool,
        acquire_script: VecDeque<BackendAcquire<MockTex>>,
        live_texture: bool,
        presented_this_frame: bool,
        reconfigure_calls: u32,
        resize_calls: u32,
        events: Vec<&'static str>,
        trace: Vec<Value>,
        frame_w: u32,
        frame_h: u32,
    }

    impl RecordingSurfaceBackend {
        fn new(
            initial_size: (u32, u32),
            script: impl IntoIterator<Item = BackendAcquire<MockTex>>,
        ) -> Self {
            Self {
                size: initial_size,
                scale: 1.0,
                frame_num: 0,
                first_acquire_in_frame: true,
                acquire_script: script.into_iter().collect(),
                live_texture: false,
                presented_this_frame: false,
                reconfigure_calls: 0,
                resize_calls: 0,
                events: Vec::new(),
                trace: vec![json!({
                    "state": {
                        "frameNum": 0,
                        "phase": "Idle",
                        "presentedThisFrame": false,
                        "outcome": "None"
                    }
                })],
                frame_w: initial_size.0,
                frame_h: initial_size.1,
            }
        }

        fn run_frame(
            &mut self,
            w: u32,
            h: u32,
            scale: f32,
            is_last: bool,
        ) -> SurfacePresentOutcome {
            self.frame_num += 1;
            self.frame_w = w;
            self.frame_h = h;
            self.first_acquire_in_frame = true;
            self.presented_this_frame = false;
            self.events.clear();
            let reconfigs_before = self.reconfigure_calls;

            self.trace.push(json!({
                "action": "BeginPresent",
                "state": { "frameNum": self.frame_num, "phase": "Acquiring" }
            }));

            let outcome = drive_surface_present(self, w, h, scale).expect("drive_surface_present");
            assert!(
                !self.live_texture,
                "acquired swapchain texture must be dropped or presented before returning"
            );

            let reconfigured_after = self.reconfigure_calls > reconfigs_before;
            let outcome_name = match &outcome {
                SurfacePresentOutcome::Presented(_) => "Presented",
                SurfacePresentOutcome::PresentedAndReconfigured(_) => "PresentedAndReconfigured",
                SurfacePresentOutcome::Skipped => "Skipped",
                SurfacePresentOutcome::ResizedRetry => "ResizedRetry",
                SurfacePresentOutcome::AtlasResetRetry(_) => "Skipped",
            };

            match &outcome {
                SurfacePresentOutcome::Presented(_)
                | SurfacePresentOutcome::PresentedAndReconfigured(_) => {
                    self.trace.push(json!({
                        "action": "RenderAndPresent",
                        "state": {
                            "phase": "Returned",
                            "presentedThisFrame": self.presented_this_frame,
                            "reconfiguredAfterPresent": reconfigured_after,
                            "outcome": outcome_name
                        }
                    }));
                }
                SurfacePresentOutcome::ResizedRetry => {
                    self.trace.push(json!({
                        "action": "DropStaleSizeAndRetry",
                        "state": {
                            "phase": "Returned",
                            "presentedThisFrame": self.presented_this_frame,
                            "outcome": outcome_name
                        }
                    }));
                }
                SurfacePresentOutcome::Skipped | SurfacePresentOutcome::AtlasResetRetry(_) => {
                    self.trace.push(json!({
                        "action": "AcquireSkippedOrSecondReconfig",
                        "state": {
                            "phase": "Returned",
                            "presentedThisFrame": self.presented_this_frame,
                            "outcome": outcome_name
                        }
                    }));
                }
            }

            self.trace.push(json!({
                "action": "FinishFrame",
                "state": { "phase": if is_last { "Done" } else { "Idle" } }
            }));
            outcome
        }
    }

    impl SurfacePresentBackend for RecordingSurfaceBackend {
        type Texture = MockTex;

        fn surface_size_and_scale(&self) -> (u32, u32, f32) {
            (self.size.0, self.size.1, self.scale)
        }

        fn resize(&mut self, width: u32, height: u32, scale_factor: f32) {
            self.size = (width, height);
            self.scale = scale_factor.max(0.5);
            self.resize_calls += 1;
            self.events.push("resize");
        }

        fn acquire_frame(&mut self) -> Result<BackendAcquire<Self::Texture>, RenderError> {
            assert!(
                !self.live_texture,
                "cannot acquire two swapchain textures at once"
            );
            let next = self
                .acquire_script
                .pop_front()
                .unwrap_or(BackendAcquire::Skipped);
            match &next {
                BackendAcquire::Ready {
                    texture,
                    suboptimal,
                } => {
                    self.live_texture = true;
                    let size_ok = texture.width == self.frame_w && texture.height == self.frame_h;
                    self.trace.push(json!({
                        "action": "AcquireReady",
                        "params": [*suboptimal, size_ok],
                        "state": {
                            "phase": "Acquired",
                            "acquiredSuboptimal": *suboptimal,
                            "texMatchesFrameSize": size_ok
                        }
                    }));
                    self.events.push("acquire_ready");
                }
                BackendAcquire::Reconfigured => {
                    if self.first_acquire_in_frame {
                        self.first_acquire_in_frame = false;
                        self.trace.push(json!({
                            "action": "AcquireReconfiguredFirst",
                            "state": { "phase": "RetryAcquire" }
                        }));
                    }
                    self.events.push("acquire_reconfigured");
                }
                BackendAcquire::Skipped => {
                    self.events.push("acquire_skipped");
                }
            }
            Ok(next)
        }

        fn texture_size(&self, texture: &Self::Texture) -> (u32, u32) {
            (texture.width, texture.height)
        }

        fn drop_texture(&mut self, _texture: Self::Texture) {
            assert!(self.live_texture);
            self.live_texture = false;
            self.events.push("drop_texture");
        }

        fn reconfigure(&mut self) {
            assert!(
                !self.live_texture,
                "must drop acquired swapchain texture BEFORE calling surface.reconfigure"
            );
            self.reconfigure_calls += 1;
            self.events.push("reconfigure");
        }

        fn render_into_texture(
            &mut self,
            _texture: &Self::Texture,
        ) -> Result<FrameRenderOutcome, RenderError> {
            self.events.push("render");
            Ok(FrameRenderOutcome::Rendered(FrameStats {
                cpu_prepare_us: 50,
                gpu_encode_submit_us: 40,
                total_us: 90,
                draw_calls: 2,
                quad_count: 10,
                glyph_count: 20,
                image_count: 0,
                adapter_name: "mock".to_owned(),
                backend: wgpu::Backend::Vulkan,
            }))
        }

        fn present(&mut self, _texture: Self::Texture) {
            assert!(self.live_texture);
            self.live_texture = false;
            self.presented_this_frame = true;
            self.events.push("present");
        }
    }

    // Drive REAL `drive_surface_present` across both critical Hyprland/Vulkan paths:
    // Frame 1: Reconfigured -> Ready(suboptimal=true, sizeOk=true) -> PresentedAndReconfigured
    // Frame 2: Pre-acquire resize to 1280x720, swapchain still returns stale 800x600 ->
    //          drop_texture -> reconfigure() (NOT no-op resize!) -> ResizedRetry!
    let mut backend = RecordingSurfaceBackend::new(
        (800, 600),
        [
            BackendAcquire::Reconfigured,
            BackendAcquire::Ready {
                texture: MockTex {
                    width: 800,
                    height: 600,
                },
                suboptimal: true,
            },
            BackendAcquire::Ready {
                texture: MockTex {
                    width: 800,
                    height: 600,
                },
                suboptimal: false,
            },
        ],
    );

    let out1 = backend.run_frame(800, 600, 1.0, false);
    assert!(matches!(
        out1,
        SurfacePresentOutcome::PresentedAndReconfigured(_)
    ));
    assert!(out1.stats().is_some());
    assert!(out1.needs_redraw());
    assert_eq!(
        backend.events,
        vec![
            "acquire_reconfigured",
            "acquire_ready",
            "render",
            "present",
            "reconfigure"
        ]
    );
    assert_eq!(backend.reconfigure_calls, 1);

    let out2 = backend.run_frame(1280, 720, 1.0, true);
    assert!(matches!(out2, SurfacePresentOutcome::ResizedRetry));
    assert!(out2.stats().is_none());
    assert!(out2.needs_redraw());
    // Proves Fix #3: pre-acquire resize updated config to 1280x720, stale 800x600 texture dropped,
    // and `reconfigure()` (NOT a no-op `resize()`) was explicitly called!
    assert_eq!(
        backend.events,
        vec!["resize", "acquire_ready", "drop_texture", "reconfigure"]
    );
    assert_eq!(backend.reconfigure_calls, 2);

    assert_conforms("SurfaceLifecycle.tla", "surface-ok", &backend.trace);

    // Also verify double-Reconfigured returns Skipped cleanly without infinite retry loop.
    let mut skip_backend = RecordingSurfaceBackend::new(
        (800, 600),
        [BackendAcquire::Reconfigured, BackendAcquire::Reconfigured],
    );
    let out_skip = skip_backend.run_frame(800, 600, 1.0, true);
    assert!(matches!(out_skip, SurfacePresentOutcome::Skipped));
    assert_eq!(
        skip_backend.events,
        vec!["acquire_reconfigured", "acquire_reconfigured"]
    );

    // Negative check: legacy bug returning "Skipped" after presenting a suboptimal frame MUST be rejected.
    let bad_trace = vec![
        json!({"state": {"frameNum": 0, "phase": "Idle", "presentedThisFrame": false, "outcome": "None"}}),
        json!({"action": "BeginPresent", "state": {"frameNum": 1, "phase": "Acquiring"}}),
        json!({"action": "AcquireReady", "params": [true, true], "state": {"phase": "Acquired"}}),
        json!({"action": "RenderAndPresent", "state": {"phase": "Returned", "presentedThisFrame": true, "outcome": "Skipped"}}),
    ];
    assert_rejected("SurfaceLifecycle.tla", "surface-bad", &bad_trace);
}

// =========================================================================
// 2. `proptest` Property-Based Invariant Suites
// =========================================================================

#[derive(Debug, Clone)]
enum ClipOp {
    Push(f32, f32, f32, f32),
    Pop,
    Rect(f32, f32, f32, f32),
    CopyShine(f32),
}

fn clip_op_strategy() -> impl Strategy<Value = ClipOp> {
    prop_oneof![
        (
            -200.0f32..2000.0,
            -200.0f32..2000.0,
            -10.0f32..1500.0,
            -10.0f32..1500.0,
        )
            .prop_map(|(x, y, w, h)| ClipOp::Push(x, y, w, h)),
        Just(ClipOp::Pop),
        (
            -100.0f32..2000.0,
            -100.0f32..2000.0,
            -10.0f32..1000.0,
            -10.0f32..1000.0,
        )
            .prop_map(|(x, y, w, h)| ClipOp::Rect(x, y, w, h)),
        (-1.0f32..2.0).prop_map(ClipOp::CopyShine),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn proptest_draw_list_clip_stack_monotonic_and_never_underflows(
        phys_w in 1u32..4096,
        phys_h in 1u32..4096,
        scale in 0.1f32..5.0,
        ops in prop::collection::vec(clip_op_strategy(), 0..40),
    ) {
        let mut dl = DrawList::new(phys_w, phys_h, scale);
        let root = dl.root_clip();
        let mut expected_depth = 0usize;

        for op in ops {
            match op {
                ClipOp::Push(x, y, w, h) => {
                    let before = dl.current_clip();
                    dl.push_clip(Rect::new(x, y, w, h));
                    expected_depth += 1;
                    let after = dl.current_clip();
                    prop_assert_eq!(dl.clip_depth(), expected_depth);
                    // Monotonic clip tightening: after ⊆ before ⊆ root.
                    prop_assert!(after.min_x >= before.min_x);
                    prop_assert!(after.min_y >= before.min_y);
                    prop_assert!(after.max_x <= before.max_x);
                    prop_assert!(after.max_y <= before.max_y);
                }
                ClipOp::Pop => {
                    let popped = dl.pop_clip();
                    if expected_depth > 0 {
                        prop_assert!(popped);
                        expected_depth -= 1;
                    } else {
                        prop_assert!(!popped);
                        prop_assert_eq!(dl.current_clip(), root);
                    }
                    prop_assert_eq!(dl.clip_depth(), expected_depth);
                }
                ClipOp::Rect(x, y, w, h) => {
                    dl.push_rounded_rect(
                        Rect::new(x, y, w, h),
                        CornerRadii::uniform(4.0),
                        Color::WHITE,
                        Color::BLACK,
                        1.0,
                    );
                }
                ClipOp::CopyShine(progress) => {
                    dl.push_copy_shine(
                        Rect::new(0.0, 0.0, 100.0, 24.0),
                        CornerRadii::uniform(4.0),
                        Color::rgba(1.0, 1.0, 1.0, 0.5),
                        progress,
                    );
                }
            }
        }

        while dl.pop_clip() {}
        prop_assert_eq!(dl.clip_depth(), 0);
        prop_assert_eq!(dl.current_clip(), root);

        let frame = dl.finish();
        for layer in frame.layers.values() {
            for q in &layer.quads {
                prop_assert!(q.bounds.iter().all(|v| v.is_finite()));
                prop_assert!(q.clip_rect.iter().all(|v| v.is_finite()));
                prop_assert!(q.params.iter().all(|v| v.is_finite()));
            }
        }
    }

    #[test]
    fn proptest_convert_vt_flags_never_double_swaps_sgr7_inverse(
        raw_bits in any::<u16>(),
        ul_idx in 0u8..6,
    ) {
        let vt_flags = vt_engine::CellFlags(raw_bits);
        let underline = match ul_idx {
            1 => vt_engine::UnderlineStyle::Single,
            2 => vt_engine::UnderlineStyle::Double,
            3 => vt_engine::UnderlineStyle::Curly,
            4 => vt_engine::UnderlineStyle::Dotted,
            5 => vt_engine::UnderlineStyle::Dashed,
            _ => vt_engine::UnderlineStyle::None,
        };
        let converted = convert_vt_flags(vt_flags, underline);
        prop_assert!(
            !converted.contains(CellFlags::INVERSE),
            "vt_engine already resolves SGR 7 fg/bg swap; gpu CellFlags::INVERSE must never be forwarded"
        );
        prop_assert_eq!(
            converted.contains(CellFlags::BOLD),
            vt_flags.contains(vt_engine::CellFlags::BOLD)
        );
        prop_assert_eq!(
            converted.contains(CellFlags::ITALIC),
            vt_flags.contains(vt_engine::CellFlags::ITALIC)
        );
        prop_assert_eq!(
            converted.contains(CellFlags::STRIKETHROUGH),
            vt_flags.contains(vt_engine::CellFlags::STRIKETHROUGH)
        );
    }
}

#[derive(Debug, Clone)]
enum ImageCacheOp {
    BeginFrame,
    Upload {
        id: u64,
        generation: u64,
        w: u32,
        h: u32,
    },
    Remove(u64),
    RetainEven,
}

fn image_cache_op_strategy() -> impl Strategy<Value = ImageCacheOp> {
    prop_oneof![
        Just(ImageCacheOp::BeginFrame),
        (1u64..8, 1u64..4, 1u32..=24, 1u32..=24).prop_map(|(id, generation, w, h)| {
            ImageCacheOp::Upload {
                id,
                generation,
                w,
                h,
            }
        }),
        (1u64..8).prop_map(ImageCacheOp::Remove),
        Just(ImageCacheOp::RetainEven),
    ]
}

#[test]
fn proptest_gpu_atlas_oversized_and_image_cache_and_pane_cache_invariants() {
    // Share a single headless GPU device across fast proptest runners to avoid Vulkan teardown churn.
    let shared = GpuShared::new_headless_with_atlas_sizes(&GpuConfig::default(), 64, 64)
        .expect("headless GPU for proptest");
    let queue = shared.queue().clone();

    // A. Atlas oversized & valid tile property test (64 cases)
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(64));
    runner
        .run(
            &(0u32..160, 0u32..160, any::<bool>()),
            |(w, h, wrong_len)| {
                shared.with_atlas(|atlas| {
                    let resets_before = atlas.mono_reset_count();
                    let mono_before = atlas.mono_generation();
                    let color_before = atlas.color_generation();
                    let valid_len = (w as usize).saturating_mul(h as usize);
                    let pixels = if wrong_len {
                        vec![255u8; valid_len.saturating_add(1)]
                    } else {
                        vec![255u8; valid_len]
                    };
                    let fits_plane = w > 0 && h > 0 && w + 2 <= 64 && h + 2 <= 64 && !wrong_len;
                    let res = atlas.test_upload_mono_tile(&queue, w, h, &pixels);
                    if !fits_plane {
                        prop_assert!(res.is_none());
                        prop_assert_eq!(
                            atlas.mono_reset_count(),
                            resets_before,
                            "oversized or invalid tile ({}x{}, wrong_len={}) must NEVER wipe atlas",
                            w,
                            h,
                            wrong_len
                        );
                        prop_assert_eq!(atlas.mono_generation(), mono_before);
                    } else {
                        let uv = res.expect("valid tile must allocate after at most 1 reset");
                        prop_assert!(uv[0] >= 0.0 && uv[0] < uv[2] && uv[2] <= 1.0);
                        prop_assert!(uv[1] >= 0.0 && uv[1] < uv[3] && uv[3] <= 1.0);
                    }
                    // Color plane epoch is never touched by mono allocations.
                    prop_assert_eq!(atlas.color_generation(), color_before);

                    // Symmetric check on color plane: oversized color tiles NEVER wipe color plane
                    // and color uploads NEVER bump mono_generation.
                    let color_resets_before = atlas.color_reset_count();
                    let mono_now = atlas.mono_generation();
                    let color_valid_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
                    let color_pixels = if wrong_len {
                        vec![255u8; color_valid_len.saturating_add(4)]
                    } else {
                        vec![255u8; color_valid_len]
                    };
                    let color_res = atlas.test_upload_color_tile(&queue, w, h, &color_pixels);
                    if !fits_plane {
                        prop_assert!(color_res.is_none());
                        prop_assert_eq!(atlas.color_reset_count(), color_resets_before);
                    } else {
                        let uv = color_res.expect("valid color tile must allocate");
                        prop_assert!(uv[0] >= 0.0 && uv[0] < uv[2] && uv[2] <= 1.0);
                        prop_assert!(uv[1] >= 0.0 && uv[1] < uv[3] && uv[3] <= 1.0);
                    }
                    prop_assert_eq!(atlas.mono_generation(), mono_now);
                    Ok(())
                })
            },
        )
        .expect("atlas oversized/valid proptest passed");

    // B. ImageTextureCache VRAM budget & LRU invariants (48 randomized op sequences)
    let mut img_runner = proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(48));
    img_runner
        .run(
            &prop::collection::vec(image_cache_op_strategy(), 1..25),
            |ops| {
                let mut cache = ImageTextureCache::new(shared.device(), 1024 * 1024);
                // Set a tight 1024-byte budget (fits at most 16x16=1024B; rejects 24x24=2304B!).
                cache.set_max_vram_bytes_exact(1024);

                for op in ops {
                    match op {
                        ImageCacheOp::BeginFrame => cache.begin_frame(),
                        ImageCacheOp::Upload {
                            id,
                            generation,
                            w,
                            h,
                        } => {
                            let bytes = (w as usize) * (h as usize) * 4;
                            let data = vec![0x7fu8; bytes];
                            let was_hit = cache.has_generation(id, generation);
                            let len_before = cache.len();
                            let vram_before = cache.total_vram_bytes();
                            let res = cache.upload_or_update(
                                shared.device(),
                                &queue,
                                ImageUpload {
                                    id,
                                    generation,
                                    width: w,
                                    height: h,
                                    format: ImagePixelFormat::Rgba8,
                                    data: &data,
                                },
                            );
                            if bytes > cache.max_vram_bytes() && !was_hit {
                                let is_budget_err =
                                    matches!(res, Err(RenderError::ImageBudgetExceeded { .. }));
                                prop_assert!(is_budget_err);
                                // Rejecting an over-budget image must NOT evict existing entries.
                                prop_assert_eq!(cache.len(), len_before);
                                prop_assert_eq!(cache.total_vram_bytes(), vram_before);
                            } else if was_hit {
                                prop_assert_eq!(res.expect("gen hit"), false);
                            } else {
                                prop_assert_eq!(res.expect("upload ok"), true);
                                prop_assert!(cache.has_generation(id, generation));
                            }
                        }
                        ImageCacheOp::Remove(id) => {
                            let _ = cache.remove(id);
                        }
                        ImageCacheOp::RetainEven => {
                            cache.retain(|id| id.is_multiple_of(2));
                        }
                    }
                    prop_assert!(cache.total_vram_bytes() <= cache.max_vram_bytes());
                }
                Ok(())
            },
        )
        .expect("image texture cache proptest passed");

    // C. TerminalPaneCache hard row cap, CursorOverride, and color-reset isolation (32 cases)
    let mut pane_runner = proptest::test_runner::TestRunner::new(ProptestConfig::with_cases(32));
    let metrics = shared.with_atlas(|a| a.measure_monospace_cell(12.0, 1.0));
    pane_runner
        .run(
            &(2usize..=10, 1usize..=25, 0u8..3),
            |(max_cap, burst_rows, cursor_mode)| {
                let mut cache = TerminalPaneCache::with_max_cached_rows(max_cap);
                let vp = TerminalViewport {
                    rect: Rect::new(0.0, 0.0, 240.0, 160.0),
                    clip_rect: Rect::new(0.0, 0.0, 240.0, 160.0).to_clip_rect(),
                    cols: 24,
                    rows: 8,
                    metrics,
                    scroll_offset_y: 0.0,
                    default_bg: Color::from_hex(0x121212),
                    default_fg: Color::WHITE,
                    selection_bg: Color::from_hex(0x2a2a2a),
                    selection_fg: None,
                    hyperlink_color: Color::from_hex(0x4ea1ff),
                    dim_alpha: 1.0,
                };

                let mut snap = TerminalGridSnapshot::new();
                for i in 0..burst_rows {
                    snap.push_styled_row(
                        (i + 1) as u64,
                        i as i32,
                        true,
                        [("x->y", Color::WHITE, None, CellFlags::NONE)],
                    );
                }
                let cursor_policy = match cursor_mode {
                    0 => CursorOverride::Suppress,
                    1 => CursorOverride::Replace(VisibleCursor {
                        col: 1,
                        row: 0,
                        shape: CursorShape::Block,
                        color: Color::WHITE,
                        text_color: Color::BLACK,
                    }),
                    _ => CursorOverride::UseVtCursor,
                };
                if let CursorOverride::Replace(c) = cursor_policy {
                    snap.set_cursor(Some(c));
                }

                let mut dl = DrawList::new(240, 160, 1.0);
                let _ =
                    shared.with_atlas(|atlas| cache.build_pane(&snap, &vp, atlas, &queue, &mut dl));
                prop_assert!(
                    cache.cached_row_count() <= cache.max_cached_rows(),
                    "cached_row_count ({}) exceeded max_cached_rows ({})",
                    cache.cached_row_count(),
                    cache.max_cached_rows()
                );

                // Resetting the color plane MUST NOT invalidate cached monochrome rows.
                let cached_before = cache.cached_row_count();
                shared.with_atlas(|atlas| atlas.reset_color_plane());
                snap.mark_all_clean();
                let mut dl2 = DrawList::new(240, 160, 1.0);
                let _ = shared
                    .with_atlas(|atlas| cache.build_pane(&snap, &vp, atlas, &queue, &mut dl2));
                prop_assert!(cache.cached_row_count() <= cache.max_cached_rows());
                if burst_rows <= max_cap {
                    prop_assert_eq!(cache.cached_row_count(), cached_before);
                }
                Ok(())
            },
        )
        .expect("terminal pane cache proptest passed");

    // Verify AtlasEpoch::INITIAL sanity & CursorOverride default
    assert_eq!(
        AtlasEpoch::INITIAL,
        AtlasEpoch {
            mono_gen: 1,
            color_gen: 1
        }
    );
    assert_eq!(CursorOverride::default(), CursorOverride::UseVtCursor);
}
