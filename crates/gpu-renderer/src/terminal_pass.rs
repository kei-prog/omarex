//! Zero-allocation `RowId`-cached terminal grid builder implementing the dirty-row architecture
//! from `docs/architecture.md` (Section 6.2).
//!
//! Clean rows reuse pre-shaped GPU quad & glyph instances with zero shaping, zero atlas lookups,
//! and zero per-cell `String` allocations — even when scrolled to a new Y offset or shifted by
//! fractional overscan smooth scrolling.

use std::collections::HashMap;
use std::ops::Range;

use crate::atlas::{AtlasEpoch, CellMetrics, GlyphAtlas, ShapedRunCell};
use crate::draw_list::{
    ClipRect, Color, CornerRadii, DrawList, GLYPH_MODE_MONO, GlyphInstance, QuadInstance, Rect,
    layers,
};

/// Stable row identity matching `GHOSTTY_RENDER_STATE_ROW_DATA_ID`.
pub type RowId = u64;

/// Compact bitflags describing visual terminal cell attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct CellFlags(u16);

impl CellFlags {
    pub const NONE: Self = Self(0);
    pub const BOLD: Self = Self(1 << 0);
    pub const ITALIC: Self = Self(1 << 1);
    pub const FAINT: Self = Self(1 << 2);
    pub const UNDERLINE: Self = Self(1 << 3);
    pub const DOUBLE_UNDERLINE: Self = Self(1 << 4);
    pub const CURLY_UNDERLINE: Self = Self(1 << 5);
    pub const DOTTED_UNDERLINE: Self = Self(1 << 6);
    pub const DASHED_UNDERLINE: Self = Self(1 << 7);
    pub const STRIKETHROUGH: Self = Self(1 << 8);
    pub const INVERSE: Self = Self(1 << 9);
    pub const INVISIBLE: Self = Self(1 << 10);
    pub const WIDE_TAIL: Self = Self(1 << 11);
    pub const HYPERLINK: Self = Self(1 << 12);
    pub const SELECTED: Self = Self(1 << 13);

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) == flag.0
    }

    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }
}

impl std::ops::BitOr for CellFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for CellFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

/// Borrowed styled terminal cell passed to [`TerminalPaneCache`] with zero per-cell heap strings.
#[derive(Debug, Clone, Copy)]
pub struct StyledCell<'a> {
    /// Borrowed UTF-8 slice for this cell's grapheme cluster (`""` or `" "` for blank cells).
    pub text: &'a str,
    /// 0-based column index.
    pub col: u16,
    /// Cell span width (`1` normal, `2` wide CJK/emoji).
    pub width: u8,
    /// Foreground color (before `INVERSE` swap).
    pub fg: Color,
    /// Optional explicit cell background (`None` = pane default background).
    pub bg: Option<Color>,
    /// Optional explicit underline color (defaults to effective foreground).
    pub underline_color: Option<Color>,
    /// Attribute flags.
    pub flags: CellFlags,
}

/// Terminal cursor visual shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorShape {
    #[default]
    Block,
    Bar,
    Underline,
    Hollow,
}

/// Explicit visible terminal cursor placement and visual styling (no `visible: bool`!).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisibleCursor {
    pub col: u16,
    /// Visual row relative to viewport top (can be outside `0..rows` during scroll).
    pub row: i32,
    pub shape: CursorShape,
    pub color: Color,
    /// Foreground contrast color for characters under a solid `Block` cursor.
    pub text_color: Color,
}

/// Explicit 3-state cursor policy for `TerminalPaneCache::build_from_vt_render_state_with_cursor`.
///
/// Replaces the implicit `Option<TerminalCursor { visible: bool }>` double-optionality.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum CursorOverride {
    /// Render the live PTY cursor from `vt_engine::RenderState` (if visible in viewport).
    #[default]
    UseVtCursor,
    /// Suppress cursor rendering completely (e.g. Copy Mode cursor scrolled off viewport).
    Suppress,
    /// Replace the live PTY cursor with an explicit visible cursor (e.g. Copy Mode block cursor).
    Replace(VisibleCursor),
}

/// Viewport geometry, cell metrics, smooth scroll overscan offset, and theme colors for one pane.
#[derive(Debug, Clone, Copy)]
pub struct TerminalViewport {
    /// Inner terminal grid rect in logical pixels.
    pub rect: Rect,
    /// Pane scissor clip rect in logical pixels (clips overscan smooth-scroll rows cleanly).
    pub clip_rect: ClipRect,
    pub cols: u16,
    pub rows: u16,
    pub metrics: CellMetrics,
    /// Fractional Y pixel offset in logical pixels for overscan smooth scrolling
    /// (typically in `(-cell_height, +cell_height)`).
    pub scroll_offset_y: f32,
    pub default_bg: Color,
    pub default_fg: Color,
    pub selection_bg: Color,
    pub selection_fg: Option<Color>,
    pub hyperlink_color: Color,
    /// Inactive pane fade multiplier (`1.0` active, `0.78` dimmed inactive pane).
    pub dim_alpha: f32,
}

/// Zero-allocation terminal row data source implemented by `vt-engine` adapters or snapshots.
pub trait TerminalRowSource {
    /// Total rows to render (including optional overscan rows above/below the viewport).
    fn row_count(&self) -> usize;
    /// Returns `(row_id, visual_row_index, is_dirty)`.
    ///
    /// `visual_row_index` is `0..rows` for viewport rows, `-1` for overscan above,
    /// and `rows` for overscan below.
    fn row_meta(&self, idx: usize) -> (RowId, i32, bool);
    /// Visits styled cells of row `idx` without heap-allocating `String`s.
    fn visit_row_cells(&self, idx: usize, visit: &mut dyn FnMut(StyledCell<'_>));
    /// Optional visible cursor to draw over the terminal grid.
    fn cursor(&self) -> Option<VisibleCursor>;
}

/// Telemetry returned by [`TerminalPaneCache::build_pane`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TerminalBuildStats {
    pub total_rows: usize,
    pub rebuilt_rows: usize,
    pub cached_rows: usize,
    pub bg_quads: usize,
    pub fg_quads: usize,
    pub glyphs: usize,
    /// Number of mid-pane retries triggered by a glyph atlas overflow reset.
    pub atlas_reset_retries: u32,
}

#[derive(Debug, Clone)]
struct CachedRow {
    /// Row-local (`y = 0` at row top) background & selection quads in physical pixels.
    bg_quads: Vec<QuadInstance>,
    /// Row-local (`y = 0` at row top) underline & strikethrough quads in physical pixels.
    decor_quads: Vec<QuadInstance>,
    /// Row-local (`y = 0` at row top) atlas glyph instances in physical pixels.
    glyphs: Vec<GlyphInstance>,
    /// Whether any cached glyph samples the R8 monochrome atlas plane.
    uses_mono_atlas: bool,
    /// Whether any cached glyph samples the RGBA8 color atlas plane.
    uses_color_atlas: bool,
    last_used_frame: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnderlineStyle {
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Debug, Clone, Copy)]
struct ActiveBgSpan {
    start_col: u16,
    end_col: u16,
    color: Color,
    is_selection: bool,
}

#[derive(Debug, Clone, Copy)]
struct ActiveUnderlineSpan {
    start_col: u16,
    end_col: u16,
    color: Color,
    style: UnderlineStyle,
}

#[derive(Debug, Clone, Copy)]
struct ActiveStrikeSpan {
    start_col: u16,
    end_col: u16,
    color: Color,
}

/// Reusable per-row shaping scratch buffers owned by [`TerminalPaneCache`] (0 steady-state allocs).
#[derive(Default)]
struct RowScratch {
    run_text: String,
    run_cells: Vec<ShapedRunCell>,
}

/// Complete cache-invalidation key for [`TerminalPaneCache`] (replaces 12 sentinel fields).
#[derive(Debug, Clone, Copy, PartialEq)]
struct TerminalCacheKey {
    mono_gen: u64,
    scale_bits: u32,
    font_size_bits: u32,
    cell_w_bits: u32,
    cell_h_bits: u32,
    cols: u16,
    rows: u16,
    default_bg: Color,
    default_fg: Color,
    selection_bg: Color,
    selection_fg: Option<Color>,
    hyperlink_color: Color,
}

impl TerminalCacheKey {
    fn from_viewport(mono_gen: u64, viewport: &TerminalViewport, scale: f32) -> Self {
        Self {
            mono_gen,
            scale_bits: scale.to_bits(),
            font_size_bits: viewport.metrics.font_size.to_bits(),
            cell_w_bits: viewport.metrics.cell_width.to_bits(),
            cell_h_bits: viewport.metrics.cell_height.to_bits(),
            cols: viewport.cols,
            rows: viewport.rows,
            default_bg: viewport.default_bg,
            default_fg: viewport.default_fg,
            selection_bg: viewport.selection_bg,
            selection_fg: viewport.selection_fg,
            hyperlink_color: viewport.hyperlink_color,
        }
    }
}

/// Precomputed physical-pixel metrics shared by `build_pane` and `build_from_vt_render_state_with_cursor`.
#[derive(Clone, Copy)]
struct PreparedViewport {
    scale: f32,
    cell_w_px: f32,
    cell_h_px: f32,
    baseline_px: f32,
    underline_y_px: f32,
    underline_thick_px: f32,
    strike_y_px: f32,
    font_size_px: f32,
    origin_x_px: f32,
    origin_y_px: f32,
    scroll_px: f32,
    clip_px: [f32; 4],
    dim: f32,
}

impl PreparedViewport {
    fn compute(viewport: &TerminalViewport, draw_list: &DrawList) -> Self {
        let scale = viewport.metrics.scale_factor.max(0.5);
        Self {
            scale,
            cell_w_px: (viewport.metrics.cell_width * scale).round().max(1.0),
            cell_h_px: (viewport.metrics.cell_height * scale).round().max(1.0),
            baseline_px: (viewport.metrics.baseline_y * scale).round(),
            underline_y_px: (viewport.metrics.underline_y * scale).round(),
            underline_thick_px: (viewport.metrics.underline_thickness * scale)
                .round()
                .max(1.0),
            strike_y_px: (viewport.metrics.strikethrough_y * scale).round(),
            font_size_px: viewport.metrics.font_size * scale,
            origin_x_px: (viewport.rect.x * scale).round(),
            origin_y_px: (viewport.rect.y * scale).round(),
            scroll_px: viewport.scroll_offset_y * scale,
            clip_px: viewport
                .clip_rect
                .intersect(draw_list.current_clip())
                .scale(scale)
                .to_array(),
            dim: viewport.dim_alpha.clamp(0.0, 1.0),
        }
    }

    fn block_cursor_cell(&self, cursor: Option<VisibleCursor>) -> Option<(i32, f32, f32, Color)> {
        cursor.filter(|c| c.shape == CursorShape::Block).map(|c| {
            (
                c.row,
                self.origin_x_px + f32::from(c.col) * self.cell_w_px,
                self.cell_w_px,
                c.text_color,
            )
        })
    }
}

/// Per-pane incremental terminal instance cache keyed by stable `RowId`.
pub struct TerminalPaneCache {
    rows: HashMap<[u64; 2], CachedRow>,
    row_scratch: RowScratch,
    frame_counter: u64,
    /// `None` until the first frame populates the cache (no zero/TRANSPARENT sentinels).
    cache_key: Option<TerminalCacheKey>,
    last_color_gen: u64,
    max_cached_rows: usize,
}

impl Default for TerminalPaneCache {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalPaneCache {
    pub fn new() -> Self {
        Self::with_max_cached_rows(512)
    }

    /// Creates a cache with an explicit hard upper bound on retained rows (min 1).
    pub fn with_max_cached_rows(max_cached_rows: usize) -> Self {
        let cap = max_cached_rows.max(1);
        Self {
            rows: HashMap::with_capacity(cap.min(96)),
            row_scratch: RowScratch {
                run_text: String::with_capacity(128),
                run_cells: Vec::with_capacity(64),
            },
            frame_counter: 0,
            cache_key: None,
            last_color_gen: 0,
            max_cached_rows: cap,
        }
    }

    pub fn cached_row_count(&self) -> usize {
        self.rows.len()
    }

    pub fn max_cached_rows(&self) -> usize {
        self.max_cached_rows
    }

    pub fn clear(&mut self) {
        self.rows.clear();
        self.cache_key = None;
    }

    /// Incrementally builds terminal GPU instances for `source` into `draw_list`,
    /// reusing cached rows for every clean `RowId` and automatically retrying once
    /// if a glyph atlas plane resets mid-pane so emitted UVs are always epoch-coherent.
    pub fn build_pane(
        &mut self,
        source: &impl TerminalRowSource,
        viewport: &TerminalViewport,
        atlas: &mut GlyphAtlas,
        queue: &wgpu::Queue,
        draw_list: &mut DrawList,
    ) -> TerminalBuildStats {
        let prep = PreparedViewport::compute(viewport, draw_list);
        let resolved_cursor = source.cursor();
        let block_cursor_cell = prep.block_cursor_cell(resolved_cursor);
        let bg_mark = draw_list.layer_raw_counts(layers::TERMINAL_BG);
        let fg_mark = draw_list.layer_raw_counts(layers::TERMINAL_FG);

        self.frame_counter = self.frame_counter.saturating_add(1);
        let mut retries = 0u32;

        let (mut stats, emitted_mono, emitted_color, still_invalidated) = loop {
            draw_list.truncate_layer_raw(layers::TERMINAL_BG, bg_mark.0, bg_mark.1);
            draw_list.truncate_layer_raw(layers::TERMINAL_FG, fg_mark.0, fg_mark.1);

            let epoch_before = atlas.epoch();
            self.invalidate_if_metrics_changed(epoch_before, viewport, prep.scale);

            let row_count = source.row_count();
            let mut stats = TerminalBuildStats {
                total_rows: row_count,
                atlas_reset_retries: retries,
                ..Default::default()
            };
            let mut emitted_mono = false;
            let mut emitted_color = false;

            for idx in 0..row_count {
                let (row_id, visual_row, is_dirty) = source.row_meta(idx);
                let row_key = [row_id, 0];

                let needs_rebuild = is_dirty || !self.rows.contains_key(&row_key);
                if needs_rebuild {
                    let mut row_cache = take_or_alloc_row(
                        &mut self.rows,
                        row_key,
                        viewport.cols as usize,
                        self.frame_counter,
                    );
                    let mut row_builder =
                        RowSpanBuilder::new(&prep, viewport, &mut self.row_scratch);
                    source.visit_row_cells(idx, &mut |cell| {
                        row_builder.push_cell(cell, atlas, queue, &mut row_cache);
                    });
                    row_builder.finish(atlas, queue, &mut row_cache);
                    row_cache.uses_mono_atlas =
                        row_cache.glyphs.iter().any(|g| g.mode == GLYPH_MODE_MONO);
                    row_cache.uses_color_atlas =
                        row_cache.glyphs.iter().any(|g| g.mode != GLYPH_MODE_MONO);
                    self.rows.insert(row_key, row_cache);
                    stats.rebuilt_rows += 1;
                } else {
                    stats.cached_rows += 1;
                }

                if let Some(row_cache) = self.rows.get_mut(&row_key) {
                    emitted_mono |= row_cache.uses_mono_atlas;
                    emitted_color |= row_cache.uses_color_atlas;
                    emit_row_at_visual_y(
                        row_cache,
                        visual_row,
                        self.frame_counter,
                        &prep,
                        block_cursor_cell,
                        draw_list,
                        &mut stats,
                    );
                }
            }

            let epoch_after = atlas.epoch();
            let invalidated = (emitted_mono && epoch_after.mono_gen != epoch_before.mono_gen)
                || (emitted_color && epoch_after.color_gen != epoch_before.color_gen);
            if invalidated && retries == 0 {
                retries = 1;
                continue;
            }
            break (stats, emitted_mono, emitted_color, invalidated);
        };

        if let Some(cursor) = resolved_cursor {
            emit_cursor(cursor, &prep, draw_list, &mut stats);
        }
        if still_invalidated {
            draw_list.mark_raw_glyphs_stale();
        } else {
            draw_list.stamp_raw_glyph_epoch_planes(atlas.epoch(), emitted_mono, emitted_color);
        }
        self.prune_stale_rows();
        stats
    }

    /// Zero-allocation direct adapter from `vt_engine::RenderState` (after `begin_update` +
    /// `end_update`) into [`DrawList`], preserving full 128-bit `libghostty-vt` `RowId` caching.
    pub fn build_from_vt_render_state(
        &mut self,
        state: &mut vt_engine::RenderState,
        viewport: &TerminalViewport,
        atlas: &mut GlyphAtlas,
        queue: &wgpu::Queue,
        draw_list: &mut DrawList,
    ) -> Result<TerminalBuildStats, vt_engine::VtError> {
        self.build_from_vt_render_state_with_cursor(
            state,
            viewport,
            atlas,
            queue,
            draw_list,
            CursorOverride::UseVtCursor,
        )
    }

    /// Same as [`Self::build_from_vt_render_state`], using an explicit [`CursorOverride`]
    /// (`UseVtCursor | Suppress | Replace(VisibleCursor)`).
    pub fn build_from_vt_render_state_with_cursor(
        &mut self,
        state: &mut vt_engine::RenderState,
        viewport: &TerminalViewport,
        atlas: &mut GlyphAtlas,
        queue: &wgpu::Queue,
        draw_list: &mut DrawList,
        cursor_override: CursorOverride,
    ) -> Result<TerminalBuildStats, vt_engine::VtError> {
        let prep = PreparedViewport::compute(viewport, draw_list);
        let vt_cursor = state.cursor();
        let cursor_color = state
            .colors()
            .cursor
            .map(Color::from)
            .unwrap_or(viewport.default_fg);

        let resolved_cursor: Option<VisibleCursor> = match cursor_override {
            CursorOverride::Replace(cursor) => Some(cursor),
            CursorOverride::Suppress => None,
            CursorOverride::UseVtCursor => {
                if vt_cursor.visible
                    && let Some((col, row)) = vt_cursor.viewport_pos
                {
                    let shape = match vt_cursor.style {
                        vt_engine::CursorStyle::Bar => CursorShape::Bar,
                        vt_engine::CursorStyle::Block => CursorShape::Block,
                        vt_engine::CursorStyle::Underline => CursorShape::Underline,
                        vt_engine::CursorStyle::BlockHollow => CursorShape::Hollow,
                    };
                    Some(VisibleCursor {
                        col,
                        row: i32::from(row),
                        shape,
                        color: cursor_color,
                        text_color: viewport.default_bg,
                    })
                } else {
                    None
                }
            }
        };
        let block_cursor_cell = prep.block_cursor_cell(resolved_cursor);
        let bg_mark = draw_list.layer_raw_counts(layers::TERMINAL_BG);
        let fg_mark = draw_list.layer_raw_counts(layers::TERMINAL_FG);

        self.frame_counter = self.frame_counter.saturating_add(1);
        let mut retries = 0u32;

        let (mut stats, emitted_mono, emitted_color, still_invalidated) = loop {
            draw_list.truncate_layer_raw(layers::TERMINAL_BG, bg_mark.0, bg_mark.1);
            draw_list.truncate_layer_raw(layers::TERMINAL_FG, fg_mark.0, fg_mark.1);

            let epoch_before = atlas.epoch();
            self.invalidate_if_metrics_changed(epoch_before, viewport, prep.scale);

            let mut stats = TerminalBuildStats {
                atlas_reset_retries: retries,
                ..Default::default()
            };
            let mut emitted_mono = false;
            let mut emitted_color = false;
            let frame_counter = self.frame_counter;
            let rows_cache = &mut self.rows;
            let row_scratch = &mut self.row_scratch;

            state.for_each_row(|dirty_row| {
                stats.total_rows += 1;
                let row_key = dirty_row.row_id.0;
                let needs_rebuild = dirty_row.dirty || !rows_cache.contains_key(&row_key);

                if needs_rebuild {
                    let mut row_cache = take_or_alloc_row(
                        rows_cache,
                        row_key,
                        dirty_row.cells.len(),
                        frame_counter,
                    );
                    let mut row_builder = RowSpanBuilder::new(&prep, viewport, row_scratch);

                    let mut utf8_buf = [0u8; 4];
                    for (col_idx, cell) in dirty_row.cells.iter().enumerate() {
                        let col = col_idx as u16;
                        let width = match cell.wide {
                            vt_engine::CellWide::Wide => 2,
                            _ => 1,
                        };
                        let mut flags = convert_vt_flags(cell.flags, cell.underline);
                        if cell.wide == vt_engine::CellWide::SpacerTail {
                            flags |= CellFlags::WIDE_TAIL;
                        }
                        if let Some(sel) = dirty_row.selection
                            && col >= sel.start_x
                            && col <= sel.end_x
                        {
                            flags |= CellFlags::SELECTED;
                        }
                        let text: &str = match cell.content {
                            vt_engine::CellContent::Empty | vt_engine::CellContent::BgOnly => "",
                            vt_engine::CellContent::Codepoint(ch) => ch.encode_utf8(&mut utf8_buf),
                            vt_engine::CellContent::Grapheme { .. } => {
                                dirty_row.cell_grapheme(cell).unwrap_or("")
                            }
                        };

                        row_builder.push_cell(
                            StyledCell {
                                text,
                                col,
                                width,
                                fg: Color::from(cell.fg),
                                bg: cell.bg.map(Color::from),
                                underline_color: cell.underline_color.map(Color::from),
                                flags,
                            },
                            atlas,
                            queue,
                            &mut row_cache,
                        );
                    }
                    row_builder.finish(atlas, queue, &mut row_cache);
                    row_cache.uses_mono_atlas =
                        row_cache.glyphs.iter().any(|g| g.mode == GLYPH_MODE_MONO);
                    row_cache.uses_color_atlas =
                        row_cache.glyphs.iter().any(|g| g.mode != GLYPH_MODE_MONO);
                    rows_cache.insert(row_key, row_cache);
                    stats.rebuilt_rows += 1;
                } else {
                    stats.cached_rows += 1;
                }

                if let Some(row_cache) = rows_cache.get_mut(&row_key) {
                    emitted_mono |= row_cache.uses_mono_atlas;
                    emitted_color |= row_cache.uses_color_atlas;
                    emit_row_at_visual_y(
                        row_cache,
                        dirty_row.viewport_y,
                        frame_counter,
                        &prep,
                        block_cursor_cell,
                        draw_list,
                        &mut stats,
                    );
                }
            })?;

            let epoch_after = atlas.epoch();
            let invalidated = (emitted_mono && epoch_after.mono_gen != epoch_before.mono_gen)
                || (emitted_color && epoch_after.color_gen != epoch_before.color_gen);
            if invalidated && retries == 0 {
                retries = 1;
                continue;
            }
            break (stats, emitted_mono, emitted_color, invalidated);
        };

        if let Some(cursor) = resolved_cursor {
            emit_cursor(cursor, &prep, draw_list, &mut stats);
        }
        if still_invalidated {
            draw_list.mark_raw_glyphs_stale();
        } else {
            draw_list.stamp_raw_glyph_epoch_planes(atlas.epoch(), emitted_mono, emitted_color);
        }
        self.prune_stale_rows();
        Ok(stats)
    }

    fn invalidate_if_metrics_changed(
        &mut self,
        atlas_epoch: AtlasEpoch,
        viewport: &TerminalViewport,
        scale: f32,
    ) {
        let next_key = TerminalCacheKey::from_viewport(atlas_epoch.mono_gen, viewport, scale);
        if self.cache_key != Some(next_key) {
            self.rows.clear();
            self.cache_key = Some(next_key);
            self.last_color_gen = atlas_epoch.color_gen;
        } else if self.last_color_gen != atlas_epoch.color_gen {
            // Color-plane overflow only invalidates rows that sampled the color atlas,
            // preserving all monochrome terminal rows (MonoCacheIsolatedFromColorReset).
            self.rows.retain(|_, row| !row.uses_color_atlas);
            self.last_color_gen = atlas_epoch.color_gen;
        }
    }

    fn prune_stale_rows(&mut self) {
        if self.rows.len() <= self.max_cached_rows {
            return;
        }
        let cutoff = self.frame_counter.saturating_sub(120);
        self.rows.retain(|_, row| row.last_used_frame >= cutoff);

        // Hard cap: even during rapid scroll bursts within 120 frames, evict oldest entries
        // so `self.rows.len() <= self.max_cached_rows` always holds.
        if self.rows.len() > self.max_cached_rows {
            let excess = self.rows.len() - self.max_cached_rows;
            let mut by_age: Vec<([u64; 2], u64)> = self
                .rows
                .iter()
                .map(|(&k, row)| (k, row.last_used_frame))
                .collect();
            by_age.sort_unstable_by_key(|&(k, frame)| (frame, k));
            for (k, _) in by_age.into_iter().take(excess) {
                self.rows.remove(&k);
            }
        }
    }
}

fn take_or_alloc_row(
    rows: &mut HashMap<[u64; 2], CachedRow>,
    row_key: [u64; 2],
    glyph_cap: usize,
    frame_counter: u64,
) -> CachedRow {
    let mut row_cache = rows.remove(&row_key).unwrap_or(CachedRow {
        bg_quads: Vec::with_capacity(8),
        decor_quads: Vec::with_capacity(4),
        glyphs: Vec::with_capacity(glyph_cap),
        uses_mono_atlas: false,
        uses_color_atlas: false,
        last_used_frame: frame_counter,
    });
    row_cache.bg_quads.clear();
    row_cache.decor_quads.clear();
    row_cache.glyphs.clear();
    row_cache.uses_mono_atlas = false;
    row_cache.uses_color_atlas = false;
    row_cache.last_used_frame = frame_counter;
    row_cache
}

fn emit_row_at_visual_y(
    row_cache: &mut CachedRow,
    visual_row: i32,
    frame_counter: u64,
    prep: &PreparedViewport,
    block_cursor_cell: Option<(i32, f32, f32, Color)>,
    draw_list: &mut DrawList,
    stats: &mut TerminalBuildStats,
) {
    row_cache.last_used_frame = frame_counter;
    let row_y_px = prep.origin_y_px + (visual_row as f32) * prep.cell_h_px + prep.scroll_px;
    let row_cursor_cell = block_cursor_cell
        .filter(|&(cur_row, _, _, _)| cur_row == visual_row)
        .map(|(_, x, w, col)| (x, w, col));
    emit_cached_row(
        row_cache,
        prep.origin_x_px,
        row_y_px,
        prep.clip_px,
        prep.dim,
        row_cursor_cell,
        draw_list,
        stats,
    );
}

fn resolve_underline_style(flags: CellFlags) -> Option<UnderlineStyle> {
    if flags.contains(CellFlags::CURLY_UNDERLINE) {
        Some(UnderlineStyle::Curly)
    } else if flags.contains(CellFlags::DOUBLE_UNDERLINE) {
        Some(UnderlineStyle::Double)
    } else if flags.contains(CellFlags::DOTTED_UNDERLINE) {
        Some(UnderlineStyle::Dotted)
    } else if flags.contains(CellFlags::DASHED_UNDERLINE) {
        Some(UnderlineStyle::Dashed)
    } else if flags.contains(CellFlags::UNDERLINE) || flags.contains(CellFlags::HYPERLINK) {
        Some(UnderlineStyle::Single)
    } else {
        None
    }
}

pub(crate) fn convert_vt_flags(
    vt: vt_engine::CellFlags,
    underline: vt_engine::UnderlineStyle,
) -> CellFlags {
    let mut out = CellFlags::NONE;
    if vt.contains(vt_engine::CellFlags::BOLD) {
        out |= CellFlags::BOLD;
    }
    if vt.contains(vt_engine::CellFlags::ITALIC) {
        out |= CellFlags::ITALIC;
    }
    if vt.contains(vt_engine::CellFlags::FAINT) {
        out |= CellFlags::FAINT;
    }
    // NOTE: Do NOT forward `vt_engine::CellFlags::INVERSE` into `gpu_renderer::CellFlags::INVERSE`.
    // `vt_engine` already resolves SGR 7 (inverse video) by swapping `cell.fg` and `cell.bg`
    // while building `RenderState` (keeping the flag set for metadata), whereas
    // `RowSpanBuilder::push_cell` swaps `fg`/`bg` again whenever `gpu_renderer::CellFlags::INVERSE`
    // is set (for callers using `TerminalGridSnapshot` directly). Forwarding `INVERSE` here
    // double-swapped fg/bg and cancelled out all SGR 7 reverse-video highlights.
    if vt.contains(vt_engine::CellFlags::INVISIBLE) {
        out |= CellFlags::INVISIBLE;
    }
    if vt.contains(vt_engine::CellFlags::STRIKETHROUGH) {
        out |= CellFlags::STRIKETHROUGH;
    }
    if vt.contains(vt_engine::CellFlags::HYPERLINK) {
        out |= CellFlags::HYPERLINK;
    }
    if vt.contains(vt_engine::CellFlags::SELECTED) {
        out |= CellFlags::SELECTED;
    }
    match underline {
        vt_engine::UnderlineStyle::None => {}
        vt_engine::UnderlineStyle::Single => out |= CellFlags::UNDERLINE,
        vt_engine::UnderlineStyle::Double => out |= CellFlags::DOUBLE_UNDERLINE,
        vt_engine::UnderlineStyle::Curly => out |= CellFlags::CURLY_UNDERLINE,
        vt_engine::UnderlineStyle::Dotted => out |= CellFlags::DOTTED_UNDERLINE,
        vt_engine::UnderlineStyle::Dashed => out |= CellFlags::DASHED_UNDERLINE,
    }
    out
}

#[inline]
fn is_ligature_candidate_ascii(ch: char) -> bool {
    matches!(
        ch,
        '!' | '#'
            | '$'
            | '%'
            | '&'
            | '*'
            | '+'
            | '-'
            | '.'
            | '/'
            | ':'
            | ';'
            | '<'
            | '='
            | '>'
            | '?'
            | '@'
            | '\\'
            | '^'
            | '_'
            | '|'
            | '~'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextRunKind {
    AsciiPunct,
    Complex,
}

#[derive(Clone, Copy, PartialEq)]
struct ActiveTextRunStyle {
    fg: Color,
    bold: bool,
    italic: bool,
    selected: bool,
    kind: TextRunKind,
    last_end_col: u16,
}

/// Explicit state machine owning the coupling between active run style and `RowScratch` buffers:
/// `Idle` guarantees `scratch.run_cells` / `scratch.run_text` are empty;
/// `Active` guarantees at least one cell has been pushed.
enum TextRunState {
    Idle,
    Active(ActiveTextRunStyle),
}

struct TextRunAccumulator<'v> {
    state: TextRunState,
    scratch: &'v mut RowScratch,
}

impl<'v> TextRunAccumulator<'v> {
    fn new(scratch: &'v mut RowScratch) -> Self {
        scratch.run_text.clear();
        scratch.run_cells.clear();
        Self {
            state: TextRunState::Idle,
            scratch,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_segment(
        &mut self,
        kind: TextRunKind,
        col: u16,
        end_col: u16,
        span_cols: u16,
        fg: Color,
        bold: bool,
        italic: bool,
        selected: bool,
        text: &str,
        prep: &PreparedViewport,
        atlas: &mut GlyphAtlas,
        queue: &wgpu::Queue,
        row_cache: &mut CachedRow,
    ) {
        let can_extend = matches!(
            self.state,
            TextRunState::Active(s)
                if s.kind == kind
                    && s.last_end_col == col
                    && s.fg == fg
                    && s.bold == bold
                    && s.italic == italic
                    && s.selected == selected
        );
        if can_extend {
            if let TextRunState::Active(ref mut s) = self.state {
                s.last_end_col = end_col;
            }
        } else {
            self.flush(prep, atlas, queue, row_cache);
            self.state = TextRunState::Active(ActiveTextRunStyle {
                fg,
                bold,
                italic,
                selected,
                kind,
                last_end_col: end_col,
            });
        }
        self.scratch.run_cells.push(ShapedRunCell {
            byte_start: self.scratch.run_text.len() as u32,
            col,
            span_cols: span_cols.min(u16::from(u8::MAX)) as u8,
        });
        self.scratch.run_text.push_str(text);
    }

    fn flush(
        &mut self,
        prep: &PreparedViewport,
        atlas: &mut GlyphAtlas,
        queue: &wgpu::Queue,
        row_cache: &mut CachedRow,
    ) {
        let TextRunState::Active(style) = std::mem::replace(&mut self.state, TextRunState::Idle)
        else {
            return;
        };
        debug_assert!(!self.scratch.run_cells.is_empty());
        if style.kind == TextRunKind::AsciiPunct
            && self.scratch.run_cells.len() == 1
            && self.scratch.run_text.len() == 1
        {
            let ch = self.scratch.run_text.as_bytes()[0] as char;
            let col = self.scratch.run_cells[0].col;
            atlas.emit_terminal_ascii_glyph(
                ch,
                f32::from(col) * prep.cell_w_px,
                prep.baseline_px,
                prep.font_size_px,
                style.bold,
                style.italic,
                style.fg,
                queue,
                &mut row_cache.glyphs,
            );
        } else {
            atlas.emit_terminal_shaped_run(
                &self.scratch.run_text,
                &self.scratch.run_cells,
                prep.cell_w_px,
                prep.cell_h_px,
                prep.baseline_px,
                prep.font_size_px,
                style.bold,
                style.italic,
                style.fg,
                queue,
                &mut row_cache.glyphs,
            );
        }
        self.scratch.run_text.clear();
        self.scratch.run_cells.clear();
    }
}

struct RowSpanBuilder<'v> {
    prep: &'v PreparedViewport,
    viewport: &'v TerminalViewport,
    bg_span: Option<ActiveBgSpan>,
    ul_span: Option<ActiveUnderlineSpan>,
    strike_span: Option<ActiveStrikeSpan>,
    text_run: TextRunAccumulator<'v>,
}

impl<'v> RowSpanBuilder<'v> {
    fn new(
        prep: &'v PreparedViewport,
        viewport: &'v TerminalViewport,
        scratch: &'v mut RowScratch,
    ) -> Self {
        Self {
            prep,
            viewport,
            bg_span: None,
            ul_span: None,
            strike_span: None,
            text_run: TextRunAccumulator::new(scratch),
        }
    }

    fn push_cell(
        &mut self,
        cell: StyledCell<'_>,
        atlas: &mut GlyphAtlas,
        queue: &wgpu::Queue,
        row_cache: &mut CachedRow,
    ) {
        if cell.flags.contains(CellFlags::WIDE_TAIL) {
            return;
        }
        let span_cols = u16::from(cell.width.max(1));
        let col = cell.col;
        let end_col = col.saturating_add(span_cols);

        // Resolve effective foreground & background (INVERSE + SELECTED + FAINT).
        let mut fg = cell.fg;
        let mut bg = cell.bg;
        if cell.flags.contains(CellFlags::INVERSE) {
            let resolved_bg = bg.unwrap_or(self.viewport.default_bg);
            bg = Some(fg);
            fg = resolved_bg;
        }
        let is_selected = cell.flags.contains(CellFlags::SELECTED);
        if is_selected {
            bg = Some(self.viewport.selection_bg);
            if let Some(sel_fg) = self.viewport.selection_fg {
                fg = sel_fg;
            }
        }
        if cell.flags.contains(CellFlags::FAINT) {
            fg = fg.mul_alpha(0.60);
        }

        // Coalesce adjacent background cells of the same color.
        if let Some(bg_col) = bg {
            match self.bg_span {
                Some(ref mut s)
                    if s.end_col == col && s.color == bg_col && s.is_selection == is_selected =>
                {
                    s.end_col = end_col;
                }
                _ => {
                    flush_bg_span(
                        &mut self.bg_span,
                        self.prep.cell_w_px,
                        self.prep.cell_h_px,
                        self.prep.scale,
                        &mut row_cache.bg_quads,
                    );
                    self.bg_span = Some(ActiveBgSpan {
                        start_col: col,
                        end_col,
                        color: bg_col,
                        is_selection: is_selected,
                    });
                }
            }
        } else {
            flush_bg_span(
                &mut self.bg_span,
                self.prep.cell_w_px,
                self.prep.cell_h_px,
                self.prep.scale,
                &mut row_cache.bg_quads,
            );
        }

        // Coalesce underlines (explicit SGR underline or OSC 8 hyperlink).
        if let Some(style) = resolve_underline_style(cell.flags) {
            let ul_color = cell.underline_color.unwrap_or_else(|| {
                if cell.flags.contains(CellFlags::HYPERLINK)
                    && !cell.flags.contains(CellFlags::UNDERLINE)
                    && !cell.flags.contains(CellFlags::CURLY_UNDERLINE)
                {
                    self.viewport.hyperlink_color
                } else {
                    fg
                }
            });
            match self.ul_span {
                Some(ref mut s) if s.end_col == col && s.color == ul_color && s.style == style => {
                    s.end_col = end_col;
                }
                _ => {
                    flush_underline_span(
                        &mut self.ul_span,
                        self.prep.cell_w_px,
                        self.prep.underline_y_px,
                        self.prep.underline_thick_px,
                        self.prep.scale,
                        &mut row_cache.decor_quads,
                    );
                    self.ul_span = Some(ActiveUnderlineSpan {
                        start_col: col,
                        end_col,
                        color: ul_color,
                        style,
                    });
                }
            }
        } else {
            flush_underline_span(
                &mut self.ul_span,
                self.prep.cell_w_px,
                self.prep.underline_y_px,
                self.prep.underline_thick_px,
                self.prep.scale,
                &mut row_cache.decor_quads,
            );
        }

        // Coalesce strikethrough spans.
        if cell.flags.contains(CellFlags::STRIKETHROUGH) {
            match self.strike_span {
                Some(ref mut s) if s.end_col == col && s.color == fg => {
                    s.end_col = end_col;
                }
                _ => {
                    flush_strike_span(
                        &mut self.strike_span,
                        self.prep.cell_w_px,
                        self.prep.strike_y_px,
                        self.prep.underline_thick_px,
                        &mut row_cache.decor_quads,
                    );
                    self.strike_span = Some(ActiveStrikeSpan {
                        start_col: col,
                        end_col,
                        color: fg,
                    });
                }
            }
        } else {
            flush_strike_span(
                &mut self.strike_span,
                self.prep.cell_w_px,
                self.prep.strike_y_px,
                self.prep.underline_thick_px,
                &mut row_cache.decor_quads,
            );
        }

        // Segment row text into:
        // 1) Pure non-ligature ASCII runs -> `emit_terminal_ascii_glyph` fastpath
        // 2) Procedural box/block/Powerline single chars -> `emit_procedural_terminal_glyph`
        // 3) Contiguous ASCII operator/ligature runs & non-ASCII/complex runs -> `emit_terminal_shaped_run`
        if cell.flags.contains(CellFlags::INVISIBLE) || cell.text.is_empty() || cell.text == " " {
            self.text_run.flush(self.prep, atlas, queue, row_cache);
            return;
        }

        let bold = cell.flags.contains(CellFlags::BOLD);
        let italic = cell.flags.contains(CellFlags::ITALIC);
        let mut chars = cell.text.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            if crate::atlas::is_procedural_box_or_block(ch) {
                self.text_run.flush(self.prep, atlas, queue, row_cache);
                atlas.emit_procedural_terminal_glyph(
                    ch,
                    f32::from(col) * self.prep.cell_w_px,
                    self.prep.cell_w_px * f32::from(span_cols),
                    self.prep.cell_h_px,
                    fg,
                    queue,
                    &mut row_cache.glyphs,
                );
                return;
            }
            if ch.is_ascii() {
                if !is_ligature_candidate_ascii(ch) {
                    self.text_run.flush(self.prep, atlas, queue, row_cache);
                    atlas.emit_terminal_ascii_glyph(
                        ch,
                        f32::from(col) * self.prep.cell_w_px,
                        self.prep.baseline_px,
                        self.prep.font_size_px,
                        bold,
                        italic,
                        fg,
                        queue,
                        &mut row_cache.glyphs,
                    );
                    return;
                }
                self.text_run.push_segment(
                    TextRunKind::AsciiPunct,
                    col,
                    end_col,
                    span_cols,
                    fg,
                    bold,
                    italic,
                    is_selected,
                    cell.text,
                    self.prep,
                    atlas,
                    queue,
                    row_cache,
                );
                return;
            }
        }

        // Non-ASCII or multi-codepoint grapheme cluster run.
        self.text_run.push_segment(
            TextRunKind::Complex,
            col,
            end_col,
            span_cols,
            fg,
            bold,
            italic,
            is_selected,
            cell.text,
            self.prep,
            atlas,
            queue,
            row_cache,
        );
    }

    fn finish(mut self, atlas: &mut GlyphAtlas, queue: &wgpu::Queue, row_cache: &mut CachedRow) {
        self.text_run.flush(self.prep, atlas, queue, row_cache);
        flush_bg_span(
            &mut self.bg_span,
            self.prep.cell_w_px,
            self.prep.cell_h_px,
            self.prep.scale,
            &mut row_cache.bg_quads,
        );
        flush_underline_span(
            &mut self.ul_span,
            self.prep.cell_w_px,
            self.prep.underline_y_px,
            self.prep.underline_thick_px,
            self.prep.scale,
            &mut row_cache.decor_quads,
        );
        flush_strike_span(
            &mut self.strike_span,
            self.prep.cell_w_px,
            self.prep.strike_y_px,
            self.prep.underline_thick_px,
            &mut row_cache.decor_quads,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_cached_row(
    row_cache: &CachedRow,
    origin_x_px: f32,
    row_y_px: f32,
    clip_px: [f32; 4],
    dim: f32,
    block_cursor_cell: Option<(f32, f32, Color)>,
    draw_list: &mut DrawList,
    stats: &mut TerminalBuildStats,
) {
    for &q in &row_cache.bg_quads {
        let mut translated = q;
        translated.bounds[0] += origin_x_px;
        translated.bounds[1] += row_y_px;
        translated.clip_rect = clip_px;
        draw_list.push_raw_quad(layers::TERMINAL_BG, translated);
    }
    stats.bg_quads += row_cache.bg_quads.len();

    for &q in &row_cache.decor_quads {
        let mut translated = q;
        translated.bounds[0] += origin_x_px;
        translated.bounds[1] += row_y_px;
        translated.clip_rect = clip_px;
        translated.fill_color[3] *= dim;
        draw_list.push_raw_quad(layers::TERMINAL_FG, translated);
    }
    stats.fg_quads += row_cache.decor_quads.len();

    for &g in &row_cache.glyphs {
        let mut translated = g;
        translated.bounds[0] += origin_x_px;
        translated.bounds[1] += row_y_px;
        translated.clip_rect = clip_px;
        if let Some((cur_x, cur_w, text_color)) = block_cursor_cell
            && translated.mode == GLYPH_MODE_MONO
        {
            let glyph_cx = translated.bounds[0] + translated.bounds[2] * 0.5;
            if glyph_cx >= cur_x && glyph_cx < cur_x + cur_w {
                translated.color[0] = text_color.r;
                translated.color[1] = text_color.g;
                translated.color[2] = text_color.b;
            }
        }
        translated.color[3] *= dim;
        draw_list.push_raw_glyph(layers::TERMINAL_FG, translated);
    }
    stats.glyphs += row_cache.glyphs.len();
}

fn emit_cursor(
    cursor: VisibleCursor,
    prep: &PreparedViewport,
    draw_list: &mut DrawList,
    stats: &mut TerminalBuildStats,
) {
    let cx = prep.origin_x_px + f32::from(cursor.col) * prep.cell_w_px;
    let cy = prep.origin_y_px + (cursor.row as f32) * prep.cell_h_px + prep.scroll_px;
    let color = cursor.color.mul_alpha(prep.dim);
    let quad = match cursor.shape {
        CursorShape::Block => QuadInstance::rounded_rect(
            [cx, cy, prep.cell_w_px, prep.cell_h_px],
            prep.clip_px,
            color,
            Color::TRANSPARENT,
            CornerRadii::uniform((1.5 * prep.scale).round()).to_array(),
            0.0,
        ),
        CursorShape::Bar => QuadInstance::rounded_rect(
            [cx, cy, (2.0 * prep.scale).round().max(1.0), prep.cell_h_px],
            prep.clip_px,
            color,
            Color::TRANSPARENT,
            CornerRadii::ZERO.to_array(),
            0.0,
        ),
        CursorShape::Underline => {
            let thick = (2.0 * prep.scale).round().max(1.0);
            QuadInstance::rounded_rect(
                [cx, cy + prep.cell_h_px - thick, prep.cell_w_px, thick],
                prep.clip_px,
                color,
                Color::TRANSPARENT,
                CornerRadii::ZERO.to_array(),
                0.0,
            )
        }
        CursorShape::Hollow => QuadInstance::rounded_rect(
            [cx, cy, prep.cell_w_px, prep.cell_h_px],
            prep.clip_px,
            Color::TRANSPARENT,
            color,
            CornerRadii::uniform((1.5 * prep.scale).round()).to_array(),
            (1.5 * prep.scale).max(1.0),
        ),
    };
    let cursor_layer = match cursor.shape {
        CursorShape::Block => layers::TERMINAL_BG,
        CursorShape::Bar | CursorShape::Underline | CursorShape::Hollow => layers::TERMINAL_FG,
    };
    draw_list.push_raw_quad(cursor_layer, quad);
    stats.fg_quads += 1;
}

fn flush_bg_span(
    span: &mut Option<ActiveBgSpan>,
    cell_w_px: f32,
    cell_h_px: f32,
    scale: f32,
    out: &mut Vec<QuadInstance>,
) {
    let Some(s) = span.take() else {
        return;
    };
    let x = f32::from(s.start_col) * cell_w_px;
    let w = f32::from(s.end_col.saturating_sub(s.start_col)) * cell_w_px;
    if w <= 0.0 {
        return;
    }
    let radius = if s.is_selection {
        (3.0 * scale).round()
    } else {
        0.0
    };
    out.push(QuadInstance::rounded_rect(
        [x, 0.0, w, cell_h_px],
        ClipRect::UNBOUNDED.to_array(),
        s.color,
        Color::TRANSPARENT,
        CornerRadii::uniform(radius).to_array(),
        0.0,
    ));
}

fn flush_underline_span(
    span: &mut Option<ActiveUnderlineSpan>,
    cell_w_px: f32,
    underline_y_px: f32,
    thickness_px: f32,
    scale: f32,
    out: &mut Vec<QuadInstance>,
) {
    let Some(s) = span.take() else {
        return;
    };
    let x = f32::from(s.start_col) * cell_w_px;
    let w = f32::from(s.end_col.saturating_sub(s.start_col)) * cell_w_px;
    if w <= 0.0 {
        return;
    }
    let clip = ClipRect::UNBOUNDED.to_array();
    match s.style {
        UnderlineStyle::Single => {
            out.push(QuadInstance::rounded_rect(
                [x, underline_y_px, w, thickness_px],
                clip,
                s.color,
                Color::TRANSPARENT,
                CornerRadii::ZERO.to_array(),
                0.0,
            ));
        }
        UnderlineStyle::Double => {
            let gap = (thickness_px + scale).round().max(2.0);
            out.push(QuadInstance::rounded_rect(
                [x, (underline_y_px - gap * 0.5).max(0.0), w, thickness_px],
                clip,
                s.color,
                Color::TRANSPARENT,
                CornerRadii::ZERO.to_array(),
                0.0,
            ));
            out.push(QuadInstance::rounded_rect(
                [x, underline_y_px + gap * 0.5, w, thickness_px],
                clip,
                s.color,
                Color::TRANSPARENT,
                CornerRadii::ZERO.to_array(),
                0.0,
            ));
        }
        UnderlineStyle::Curly => {
            let amp = (1.8 * scale).max(1.2);
            let h = (amp * 2.0 + thickness_px + 2.0).ceil();
            out.push(QuadInstance::curly_underline(
                [x, underline_y_px - amp, w, h],
                clip,
                s.color,
                thickness_px,
                (cell_w_px * 0.9).max(5.0),
                amp,
            ));
        }
        UnderlineStyle::Dotted => {
            out.push(QuadInstance::dotted_underline(
                [x, underline_y_px - 1.0, w, thickness_px + 2.0],
                clip,
                s.color,
                thickness_px,
                (3.0 * scale).max(3.0),
            ));
        }
        UnderlineStyle::Dashed => {
            out.push(QuadInstance::dashed_underline(
                [x, underline_y_px - 1.0, w, thickness_px + 2.0],
                clip,
                s.color,
                thickness_px,
                (7.0 * scale).max(6.0),
            ));
        }
    }
}

fn flush_strike_span(
    span: &mut Option<ActiveStrikeSpan>,
    cell_w_px: f32,
    strike_y_px: f32,
    thickness_px: f32,
    out: &mut Vec<QuadInstance>,
) {
    let Some(s) = span.take() else {
        return;
    };
    let x = f32::from(s.start_col) * cell_w_px;
    let w = f32::from(s.end_col.saturating_sub(s.start_col)) * cell_w_px;
    if w <= 0.0 {
        return;
    }
    out.push(QuadInstance::rounded_rect(
        [x, strike_y_px, w, thickness_px],
        ClipRect::UNBOUNDED.to_array(),
        s.color,
        Color::TRANSPARENT,
        CornerRadii::ZERO.to_array(),
        0.0,
    ));
}

/// Arena-backed snapshot implementing [`TerminalRowSource`] with zero per-cell `String` allocations.
///
/// Handy for adapters, tests, and headless rendering benchmarks.
#[derive(Debug, Clone, Default)]
pub struct TerminalGridSnapshot {
    text_arena: String,
    cells: Vec<SnapshotCell>,
    rows: Vec<SnapshotRow>,
    cursor: Option<VisibleCursor>,
}

#[derive(Debug, Clone)]
struct SnapshotCell {
    text_range: Range<usize>,
    col: u16,
    width: u8,
    fg: Color,
    bg: Option<Color>,
    underline_color: Option<Color>,
    flags: CellFlags,
}

#[derive(Debug, Clone)]
struct SnapshotRow {
    id: RowId,
    visual_row: i32,
    dirty: bool,
    cell_range: Range<usize>,
}

impl TerminalGridSnapshot {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_cursor(&mut self, cursor: Option<VisibleCursor>) {
        self.cursor = cursor;
    }

    /// Marks every row clean (simulating subsequent frames where no VT bytes mutated the grid).
    pub fn mark_all_clean(&mut self) {
        for r in &mut self.rows {
            r.dirty = false;
        }
    }

    /// Marks a specific row index dirty.
    pub fn mark_row_dirty(&mut self, idx: usize) {
        if let Some(r) = self.rows.get_mut(idx) {
            r.dirty = true;
        }
    }

    /// Appends a row built from `(text, fg, bg, flags)` styled spans (each char occupies 1 cell).
    pub fn push_styled_row<'a>(
        &mut self,
        id: RowId,
        visual_row: i32,
        dirty: bool,
        spans: impl IntoIterator<Item = (&'a str, Color, Option<Color>, CellFlags)>,
    ) {
        let start_cell = self.cells.len();
        let mut col = 0u16;
        for (text, fg, bg, flags) in spans {
            for ch in text.chars() {
                let start = self.text_arena.len();
                self.text_arena.push(ch);
                let end = self.text_arena.len();
                self.cells.push(SnapshotCell {
                    text_range: start..end,
                    col,
                    width: 1,
                    fg,
                    bg,
                    underline_color: None,
                    flags,
                });
                col = col.saturating_add(1);
            }
        }
        let end_cell = self.cells.len();
        self.rows.push(SnapshotRow {
            id,
            visual_row,
            dirty,
            cell_range: start_cell..end_cell,
        });
    }
}

impl TerminalRowSource for TerminalGridSnapshot {
    fn row_count(&self) -> usize {
        self.rows.len()
    }

    fn row_meta(&self, idx: usize) -> (RowId, i32, bool) {
        let r = &self.rows[idx];
        (r.id, r.visual_row, r.dirty)
    }

    fn visit_row_cells(&self, idx: usize, visit: &mut dyn FnMut(StyledCell<'_>)) {
        let range = self.rows[idx].cell_range.clone();
        for cell in &self.cells[range] {
            visit(StyledCell {
                text: &self.text_arena[cell.text_range.clone()],
                col: cell.col,
                width: cell.width,
                fg: cell.fg,
                bg: cell.bg,
                underline_color: cell.underline_color,
                flags: cell.flags,
            });
        }
    }

    fn cursor(&self) -> Option<VisibleCursor> {
        self.cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convert_vt_flags_does_not_reapply_inverse_already_resolved_by_vt_engine() {
        let flags = convert_vt_flags(
            vt_engine::CellFlags::BOLD
                | vt_engine::CellFlags::INVERSE
                | vt_engine::CellFlags::ITALIC,
            vt_engine::UnderlineStyle::Single,
        );
        assert!(flags.contains(CellFlags::BOLD));
        assert!(flags.contains(CellFlags::ITALIC));
        assert!(flags.contains(CellFlags::UNDERLINE));
        assert!(
            !flags.contains(CellFlags::INVERSE),
            "vt_engine already swaps fg/bg for SGR 7; forwarding INVERSE double-swaps it back"
        );
    }

    #[test]
    fn set_mono_family_bumps_generation_and_color_changes_invalidate_terminal_cache() {
        let shared =
            crate::GpuShared::new_headless(&crate::GpuConfig::default()).expect("headless GPU");
        let mut cache = TerminalPaneCache::new();
        let mut snap = TerminalGridSnapshot::new();
        snap.push_styled_row(
            1,
            0,
            true,
            [
                ("hello ", Color::WHITE, None, CellFlags::NONE),
                (
                    "link",
                    Color::WHITE,
                    None,
                    CellFlags::HYPERLINK | CellFlags::SELECTED,
                ),
            ],
        );

        shared.with_atlas(|atlas| {
            let metrics1 = atlas.measure_monospace_cell(14.0, 1.0);
            let mut vp = TerminalViewport {
                rect: Rect::new(0.0, 0.0, 400.0, 100.0),
                clip_rect: ClipRect::UNBOUNDED,
                cols: 40,
                rows: 4,
                metrics: metrics1,
                scroll_offset_y: 0.0,
                default_bg: Color::from_hex(0x121212),
                default_fg: Color::from_hex(0xffffff),
                selection_bg: Color::from_hex(0x2a2a2a),
                selection_fg: Some(Color::from_hex(0xf0f0f0)),
                hyperlink_color: Color::from_hex(0x4ea1ff),
                dim_alpha: 1.0,
            };

            let mut dl = DrawList::new(400, 100, 1.0);
            let stats1 = cache.build_pane(&snap, &vp, atlas, shared.queue(), &mut dl);
            assert_eq!(stats1.rebuilt_rows, 1);
            assert_eq!(stats1.cached_rows, 0);

            // Clean row hits cache when nothing changes.
            snap.mark_all_clean();
            let mut dl = DrawList::new(400, 100, 1.0);
            let stats_hit = cache.build_pane(&snap, &vp, atlas, shared.queue(), &mut dl);
            assert_eq!(stats_hit.rebuilt_rows, 0);
            assert_eq!(stats_hit.cached_rows, 1);

            // Switching mono font family (even with identical cell metrics) must bump generation & invalidate cache.
            let gen_before = atlas.generation();
            let same_name = atlas.mono_family_name().to_owned();
            atlas.set_mono_family(same_name);
            assert_eq!(
                atlas.generation(),
                gen_before,
                "setting identical mono family should be a no-op"
            );
            atlas.set_mono_family("Liberation Mono");
            assert_eq!(atlas.generation(), gen_before + 1);
            vp.metrics = atlas.measure_monospace_cell(14.0, 1.0);

            let mut dl = DrawList::new(400, 100, 1.0);
            let stats_after_font = cache.build_pane(&snap, &vp, atlas, shared.queue(), &mut dl);
            assert_eq!(stats_after_font.rebuilt_rows, 1);
            assert_eq!(stats_after_font.cached_rows, 0);

            // Changing selection_fg invalidates cache.
            vp.selection_fg = Some(Color::from_hex(0x111111));
            let mut dl = DrawList::new(400, 100, 1.0);
            let stats_sel_fg = cache.build_pane(&snap, &vp, atlas, shared.queue(), &mut dl);
            assert_eq!(stats_sel_fg.rebuilt_rows, 1);
            assert_eq!(stats_sel_fg.cached_rows, 0);

            // Changing hyperlink_color invalidates cache.
            vp.hyperlink_color = Color::from_hex(0xff8800);
            let mut dl = DrawList::new(400, 100, 1.0);
            let stats_link = cache.build_pane(&snap, &vp, atlas, shared.queue(), &mut dl);
            assert_eq!(stats_link.rebuilt_rows, 1);
            assert_eq!(stats_link.cached_rows, 0);

            // Changing default_fg invalidates cache.
            vp.default_fg = Color::from_hex(0xcccccc);
            let mut dl = DrawList::new(400, 100, 1.0);
            let stats_fg = cache.build_pane(&snap, &vp, atlas, shared.queue(), &mut dl);
            assert_eq!(stats_fg.rebuilt_rows, 1);
            assert_eq!(stats_fg.cached_rows, 0);
        });
    }

    #[test]
    fn block_cursor_recolors_underlying_glyph_to_text_color() {
        let shared =
            crate::GpuShared::new_headless(&crate::GpuConfig::default()).expect("headless GPU");
        let mut cache = TerminalPaneCache::new();
        let mut snap = TerminalGridSnapshot::new();
        snap.push_styled_row(1, 0, true, [("abc", Color::WHITE, None, CellFlags::NONE)]);
        let cursor_text = Color::from_hex(0x121212);
        snap.set_cursor(Some(VisibleCursor {
            col: 1,
            row: 0,
            shape: CursorShape::Block,
            color: Color::WHITE,
            text_color: cursor_text,
        }));

        let frame = shared.with_atlas(|atlas| {
            let metrics = atlas.measure_monospace_cell(14.0, 1.0);
            let vp = TerminalViewport {
                rect: Rect::new(0.0, 0.0, 200.0, 60.0),
                clip_rect: ClipRect::UNBOUNDED,
                cols: 20,
                rows: 3,
                metrics,
                scroll_offset_y: 0.0,
                default_bg: cursor_text,
                default_fg: Color::WHITE,
                selection_bg: Color::from_hex(0x2a2a2a),
                selection_fg: Some(Color::WHITE),
                hyperlink_color: Color::from_hex(0x4ea1ff),
                dim_alpha: 1.0,
            };

            let mut dl = DrawList::new(200, 60, 1.0);
            let _ = cache.build_pane(&snap, &vp, atlas, shared.queue(), &mut dl);
            dl.finish()
        });
        let fg_glyphs = &frame.layers[&layers::TERMINAL_FG].raw_glyphs;
        assert_eq!(fg_glyphs.len(), 3, "expected 3 glyphs for 'abc'");
        // Glyph 0 ('a') and Glyph 2 ('c') stay white; Glyph 1 ('b') under Block cursor uses text_color.
        assert!((fg_glyphs[0].color[0] - 1.0).abs() < 0.01);
        assert!((fg_glyphs[2].color[0] - 1.0).abs() < 0.01);
        assert!(
            (fg_glyphs[1].color[0] - cursor_text.r).abs() < 0.01
                && (fg_glyphs[1].color[1] - cursor_text.g).abs() < 0.01
                && (fg_glyphs[1].color[2] - cursor_text.b).abs() < 0.01,
            "glyph under solid Block cursor should use cursor.text_color, got {:?}",
            fg_glyphs[1].color
        );
    }
}
