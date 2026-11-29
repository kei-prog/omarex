//! Deterministic, zero-allocation spring physics and slide/fade animation primitives
//! for active pane focus borders, sidebar reveals, modal transitions, and the docked viewer.

use std::time::Instant;

use crate::layout::{ChromeLayoutConfig, ChromeRects, RectF, ToolbarPosition, ViewerSplitGeometry};
use crate::modal::ModalState;
use crate::viewer::ViewerState;

/// Critically/near-critically damped 1D spring integrator with automatic settle snapping
/// so idle frames consume 0% CPU.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spring1D {
    pub value: f32,
    pub target: f32,
    pub velocity: f32,
    pub stiffness: f32,
    pub damping: f32,
    pub value_eps: f32,
    pub vel_eps: f32,
}

impl Spring1D {
    #[must_use]
    pub const fn new(
        value: f32,
        target: f32,
        stiffness: f32,
        damping: f32,
        value_eps: f32,
        vel_eps: f32,
    ) -> Self {
        Self {
            value,
            target,
            velocity: 0.0,
            stiffness,
            damping,
            value_eps,
            vel_eps,
        }
    }

    #[must_use]
    pub const fn settled(
        value: f32,
        stiffness: f32,
        damping: f32,
        value_eps: f32,
        vel_eps: f32,
    ) -> Self {
        Self::new(value, value, stiffness, damping, value_eps, vel_eps)
    }

    /// Critically damped normalized `0.0..=1.0` transition spring for sidebar/modal/viewer slides.
    #[must_use]
    pub const fn transition_settled(value: f32) -> Self {
        Self::settled(value, 360.0, 38.0, 0.004, 0.04)
    }

    #[must_use]
    pub const fn transition_from(value: f32, target: f32) -> Self {
        Self::new(value, target, 360.0, 38.0, 0.004, 0.04)
    }

    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    pub fn snap(&mut self, value: f32) {
        self.value = value;
        self.target = value;
        self.velocity = 0.0;
    }

    #[must_use]
    pub fn is_settled(&self) -> bool {
        (self.value - self.target).abs() <= self.value_eps && self.velocity.abs() <= self.vel_eps
    }

    /// Advances the spring by `dt_secs` using bounded sub-steps (`<= 1/240 s`).
    /// Returns `true` if still animating, `false` once settled.
    pub fn step(&mut self, dt_secs: f32) -> bool {
        if self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        let dt = dt_secs.clamp(0.0, 0.05);
        if dt <= 0.0 {
            return true;
        }
        let sub_steps = (dt * 240.0).ceil().clamp(1.0, 12.0) as u32;
        let sub_dt = dt / (sub_steps as f32);
        for _ in 0..sub_steps {
            let force = -self.stiffness * (self.value - self.target);
            let accel = force - self.damping * self.velocity;
            self.velocity += accel * sub_dt;
            self.value += self.velocity * sub_dt;
        }
        if self.is_settled() {
            self.value = self.target;
            self.velocity = 0.0;
            false
        } else {
            true
        }
    }
}

/// 4-axis spring rectangle for smooth active-pane border focus transitions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpringRect {
    pub x: Spring1D,
    pub y: Spring1D,
    pub w: Spring1D,
    pub h: Spring1D,
}

impl SpringRect {
    #[must_use]
    pub const fn from_rect(r: RectF) -> Self {
        const STIFFNESS: f32 = 420.0;
        const DAMPING: f32 = 36.0;
        const VALUE_EPS: f32 = 0.35;
        const VEL_EPS: f32 = 4.0;
        Self {
            x: Spring1D::settled(r.x, STIFFNESS, DAMPING, VALUE_EPS, VEL_EPS),
            y: Spring1D::settled(r.y, STIFFNESS, DAMPING, VALUE_EPS, VEL_EPS),
            w: Spring1D::settled(r.w, STIFFNESS, DAMPING, VALUE_EPS, VEL_EPS),
            h: Spring1D::settled(r.h, STIFFNESS, DAMPING, VALUE_EPS, VEL_EPS),
        }
    }

    pub fn set_target(&mut self, r: RectF) {
        self.x.set_target(r.x);
        self.y.set_target(r.y);
        self.w.set_target(r.w);
        self.h.set_target(r.h);
    }

    pub fn snap(&mut self, r: RectF) {
        self.x.snap(r.x);
        self.y.snap(r.y);
        self.w.snap(r.w);
        self.h.snap(r.h);
    }

    #[must_use]
    pub const fn current(&self) -> RectF {
        RectF::new(self.x.value, self.y.value, self.w.value, self.h.value)
    }

    #[must_use]
    pub const fn target(&self) -> RectF {
        RectF::new(self.x.target, self.y.target, self.w.target, self.h.target)
    }

    #[must_use]
    pub fn is_settled(&self) -> bool {
        self.x.is_settled() && self.y.is_settled() && self.w.is_settled() && self.h.is_settled()
    }

    pub fn step(&mut self, dt_secs: f32) -> bool {
        let sx = self.x.step(dt_secs);
        let sy = self.y.step(dt_secs);
        let sw = self.w.step(dt_secs);
        let sh = self.h.step(dt_secs);
        sx || sy || sw || sh
    }
}

/// Explicit FSM for active-pane spring border tracking.
#[derive(Debug, Default)]
pub(crate) enum ActiveBorderAnim {
    #[default]
    Uninitialized,
    Empty,
    Tracking {
        rect: SpringRect,
        block_id: String,
        viewport: (f32, f32),
        zoomed: Option<String>,
    },
}

impl ActiveBorderAnim {
    #[must_use]
    pub fn is_animating(&self) -> bool {
        matches!(self, Self::Tracking { rect, .. } if !rect.is_settled())
    }

    pub fn snap(&mut self) {
        if let Self::Tracking { rect, .. } = self {
            let target = rect.target();
            rect.snap(target);
        }
    }

    pub fn step(&mut self, dt: f32) -> bool {
        match self {
            Self::Tracking { rect, .. } => rect.step(dt),
            Self::Uninitialized | Self::Empty => false,
        }
    }

    /// Synchronizes active-border spring state against the current frame's focused pane.
    /// Snaps on first pane, window resize, or split-divider resize; animates on focus/zoom change.
    pub fn sync(
        &mut self,
        focused: Option<(&str, RectF)>,
        viewport: (f32, f32),
        zoomed: Option<&str>,
    ) -> Option<RectF> {
        let Some((block_id, target)) = focused else {
            *self = Self::Empty;
            return None;
        };

        match self {
            Self::Tracking {
                rect,
                block_id: prev_block,
                viewport: prev_viewport,
                zoomed: prev_zoomed,
            } => {
                let same_block = prev_block.as_str() == block_id;
                let zoom_changed = prev_zoomed.as_deref() != zoomed;
                let viewport_changed = *prev_viewport != viewport;

                if !same_block || zoom_changed {
                    rect.set_target(target);
                } else if viewport_changed || rect.target() != target {
                    rect.snap(target);
                }
                if !same_block {
                    prev_block.clear();
                    prev_block.push_str(block_id);
                }
                *prev_viewport = viewport;
                if zoom_changed {
                    *prev_zoomed = zoomed.map(str::to_owned);
                }
                Some(rect.current())
            }
            Self::Uninitialized | Self::Empty => {
                let rect = SpringRect::from_rect(target);
                let current = rect.current();
                *self = Self::Tracking {
                    rect,
                    block_id: block_id.to_owned(),
                    viewport,
                    zoomed: zoomed.map(str::to_owned),
                };
                Some(current)
            }
        }
    }
}

/// Explicit FSM for docked & overlay sidebar slide/fade animation.
///
/// Guarantees that switching `toolbar_position` from Left/Right sidebar to Top/Bottom tab bar
/// immediately settles to `Settled { visible: false, .. }` so a ghost overlay sidebar never hides
/// the horizontal tab bar.
#[derive(Debug, Default)]
pub(crate) enum SidebarAnim {
    #[default]
    Uninitialized,
    Settled {
        visible: bool,
        overlay: Option<(RectF, bool)>,
        auto_collapsed: bool,
    },
    SlidingDocked {
        progress: Spring1D,
        target_visible: bool,
        auto_collapsed: bool,
    },
    SlidingOverlay {
        progress: Spring1D,
        target_visible: bool,
        rect: RectF,
        is_right: bool,
        auto_collapsed: bool,
    },
}

/// Actionable render directive produced by [`SidebarAnim::sync`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct SidebarFrameState {
    pub progress: f32,
    pub target_visible: bool,
    pub use_animated_docked_layout: bool,
    pub closing_overlay_ghost: Option<(RectF, bool, f32)>,
}

impl SidebarAnim {
    #[must_use]
    pub fn is_layout_animating(&self) -> bool {
        matches!(self, Self::SlidingDocked { progress, .. } if !progress.is_settled())
    }

    #[must_use]
    pub fn is_animating(&self) -> bool {
        match self {
            Self::SlidingDocked { progress, .. } | Self::SlidingOverlay { progress, .. } => {
                !progress.is_settled()
            }
            Self::Uninitialized | Self::Settled { .. } => false,
        }
    }

    pub fn snap(&mut self) {
        *self = match *self {
            Self::Uninitialized => Self::Uninitialized,
            Self::Settled {
                visible,
                overlay,
                auto_collapsed,
            } => Self::Settled {
                visible,
                overlay,
                auto_collapsed,
            },
            Self::SlidingDocked {
                target_visible,
                auto_collapsed,
                ..
            } => Self::Settled {
                visible: target_visible,
                overlay: None,
                auto_collapsed,
            },
            Self::SlidingOverlay {
                target_visible,
                rect,
                is_right,
                auto_collapsed,
                ..
            } => Self::Settled {
                visible: target_visible,
                overlay: target_visible.then_some((rect, is_right)),
                auto_collapsed,
            },
        };
    }

    pub fn step(&mut self, dt: f32) -> bool {
        match self {
            Self::SlidingDocked {
                progress,
                target_visible,
                auto_collapsed,
            } => {
                if progress.step(dt) {
                    true
                } else {
                    *self = Self::Settled {
                        visible: *target_visible,
                        overlay: None,
                        auto_collapsed: *auto_collapsed,
                    };
                    false
                }
            }
            Self::SlidingOverlay {
                progress,
                target_visible,
                rect,
                is_right,
                auto_collapsed,
            } => {
                let still_moving = progress.step(dt);
                if still_moving && (*target_visible || progress.value > 0.005) {
                    true
                } else {
                    *self = Self::Settled {
                        visible: *target_visible,
                        overlay: target_visible.then_some((*rect, *is_right)),
                        auto_collapsed: *auto_collapsed,
                    };
                    false
                }
            }
            Self::Uninitialized | Self::Settled { .. } => false,
        }
    }

    /// Synchronizes sidebar animation state against the target chrome layout for the current frame.
    pub fn sync(
        &mut self,
        cfg: &ChromeLayoutConfig,
        chrome_target: &ChromeRects,
    ) -> SidebarFrameState {
        // Switching to horizontal Top/Bottom tab bar immediately discards any sidebar ghost!
        if !cfg.toolbar_position.is_sidebar() {
            *self = Self::Settled {
                visible: false,
                overlay: None,
                auto_collapsed: false,
            };
            return SidebarFrameState {
                progress: 0.0,
                target_visible: false,
                use_animated_docked_layout: false,
                closing_overlay_ghost: None,
            };
        }

        let target_visible = chrome_target.sidebar.is_some();
        let target_val = if target_visible { 1.0 } else { 0.0 };
        let auto_collapsed = chrome_target.sidebar_auto_collapsed;
        let is_right = cfg.toolbar_position == ToolbarPosition::Right;
        let current_overlay = if chrome_target.toolbar_is_overlay {
            chrome_target.sidebar.map(|r| (r, is_right))
        } else {
            None
        };

        // First frame initializes settled with no jump.
        if matches!(self, Self::Uninitialized) {
            *self = Self::Settled {
                visible: target_visible,
                overlay: current_overlay,
                auto_collapsed,
            };
            return SidebarFrameState {
                progress: target_val,
                target_visible,
                use_animated_docked_layout: false,
                closing_overlay_ghost: None,
            };
        }

        let prev_auto = match *self {
            Self::Settled { auto_collapsed, .. }
            | Self::SlidingDocked { auto_collapsed, .. }
            | Self::SlidingOverlay { auto_collapsed, .. } => auto_collapsed,
            Self::Uninitialized => auto_collapsed,
        };

        // Responsive auto-collapse boundary snaps immediately so layout does not rubber-band.
        if prev_auto != auto_collapsed {
            *self = Self::Settled {
                visible: target_visible,
                overlay: current_overlay,
                auto_collapsed,
            };
            return SidebarFrameState {
                progress: target_val,
                target_visible,
                use_animated_docked_layout: false,
                closing_overlay_ghost: None,
            };
        }

        // Overlay sidebar open.
        if chrome_target.toolbar_is_overlay
            && let Some(sb_rect) = chrome_target.sidebar
        {
            match self {
                Self::Settled {
                    visible: true,
                    overlay,
                    ..
                } => {
                    *overlay = Some((sb_rect, is_right));
                    return SidebarFrameState {
                        progress: 1.0,
                        target_visible: true,
                        use_animated_docked_layout: false,
                        closing_overlay_ghost: None,
                    };
                }
                Self::SlidingOverlay {
                    progress,
                    target_visible: tv,
                    rect,
                    is_right: ir,
                    auto_collapsed: ac,
                } => {
                    progress.set_target(1.0);
                    if progress.value <= 0.005 {
                        progress.value = 0.08;
                    }
                    *tv = true;
                    *rect = sb_rect;
                    *ir = is_right;
                    *ac = auto_collapsed;
                    let sp = progress.value.clamp(0.0, 1.0);
                    return SidebarFrameState {
                        progress: sp,
                        target_visible: true,
                        use_animated_docked_layout: false,
                        closing_overlay_ghost: None,
                    };
                }
                Self::Settled { visible: false, .. }
                | Self::SlidingDocked { .. }
                | Self::Uninitialized => {
                    let start = match *self {
                        Self::SlidingDocked { progress, .. } => progress.value.clamp(0.08, 1.0),
                        _ => 0.08,
                    };
                    let progress = Spring1D::transition_from(start, 1.0);
                    let sp = progress.value.clamp(0.0, 1.0);
                    *self = Self::SlidingOverlay {
                        progress,
                        target_visible: true,
                        rect: sb_rect,
                        is_right,
                        auto_collapsed,
                    };
                    return SidebarFrameState {
                        progress: sp,
                        target_visible: true,
                        use_animated_docked_layout: false,
                        closing_overlay_ghost: None,
                    };
                }
            }
        }

        // Closing an overlay sidebar (was Settled visible overlay or SlidingOverlay).
        if !target_visible {
            if let Self::Settled {
                visible: true,
                overlay: Some((prev_rect, prev_right)),
                ..
            } = *self
            {
                let progress = Spring1D::transition_from(1.0, 0.0);
                *self = Self::SlidingOverlay {
                    progress,
                    target_visible: false,
                    rect: prev_rect,
                    is_right: prev_right,
                    auto_collapsed,
                };
                return SidebarFrameState {
                    progress: 1.0,
                    target_visible: false,
                    use_animated_docked_layout: false,
                    closing_overlay_ghost: Some((prev_rect, prev_right, 1.0)),
                };
            }
            if let Self::SlidingOverlay {
                progress,
                target_visible: tv,
                rect,
                is_right: prev_right,
                auto_collapsed: ac,
            } = self
            {
                progress.set_target(0.0);
                *tv = false;
                *ac = auto_collapsed;
                let sp = progress.value.clamp(0.0, 1.0);
                if sp > 0.005 && !rect.is_empty() {
                    return SidebarFrameState {
                        progress: sp,
                        target_visible: false,
                        use_animated_docked_layout: false,
                        closing_overlay_ghost: Some((*rect, *prev_right, sp)),
                    };
                }
                *self = Self::Settled {
                    visible: false,
                    overlay: None,
                    auto_collapsed,
                };
                return SidebarFrameState {
                    progress: 0.0,
                    target_visible: false,
                    use_animated_docked_layout: false,
                    closing_overlay_ghost: None,
                };
            }
        }

        // Docked sidebar (ToolbarBehavior::Always).
        let is_docked_mode = cfg.toolbar_behavior == crate::layout::ToolbarBehavior::Always;
        if !is_docked_mode {
            *self = Self::Settled {
                visible: target_visible,
                overlay: None,
                auto_collapsed,
            };
            return SidebarFrameState {
                progress: target_val,
                target_visible,
                use_animated_docked_layout: false,
                closing_overlay_ghost: None,
            };
        }

        match self {
            Self::Settled {
                visible, overlay, ..
            } if *visible == target_visible => {
                *overlay = None;
                SidebarFrameState {
                    progress: target_val,
                    target_visible,
                    use_animated_docked_layout: false,
                    closing_overlay_ghost: None,
                }
            }
            Self::Settled { visible, .. } => {
                let start = if *visible { 1.0 } else { 0.08 };
                let progress = Spring1D::transition_from(start, target_val);
                let sp = progress.value.clamp(0.0, 1.0);
                *self = Self::SlidingDocked {
                    progress,
                    target_visible,
                    auto_collapsed,
                };
                SidebarFrameState {
                    progress: sp,
                    target_visible,
                    use_animated_docked_layout: true,
                    closing_overlay_ghost: None,
                }
            }
            Self::SlidingDocked {
                progress,
                target_visible: tv,
                auto_collapsed: ac,
            } => {
                progress.set_target(target_val);
                if target_visible && progress.value <= 0.005 {
                    progress.value = 0.08;
                }
                *tv = target_visible;
                *ac = auto_collapsed;
                let sp = progress.value.clamp(0.0, 1.0);
                SidebarFrameState {
                    progress: sp,
                    target_visible,
                    use_animated_docked_layout: true,
                    closing_overlay_ghost: None,
                }
            }
            Self::SlidingOverlay { progress, .. } => {
                let start = progress.value.clamp(0.08, 1.0);
                let next = Spring1D::transition_from(start, target_val);
                let sp = next.value.clamp(0.0, 1.0);
                *self = Self::SlidingDocked {
                    progress: next,
                    target_visible,
                    auto_collapsed,
                };
                SidebarFrameState {
                    progress: sp,
                    target_visible,
                    use_animated_docked_layout: true,
                    closing_overlay_ghost: None,
                }
            }
            Self::Uninitialized => {
                *self = Self::Settled {
                    visible: target_visible,
                    overlay: None,
                    auto_collapsed,
                };
                SidebarFrameState {
                    progress: target_val,
                    target_visible,
                    use_animated_docked_layout: false,
                    closing_overlay_ghost: None,
                }
            }
        }
    }
}

/// Explicit FSM for right-hand Viewer Pane slide open/close animation.
#[derive(Default)]
pub(crate) enum ViewerAnim {
    #[default]
    Uninitialized,
    Closed,
    Opening {
        progress: Spring1D,
        last_split: Option<ViewerSplitGeometry>,
    },
    Open {
        last_split: Option<ViewerSplitGeometry>,
    },
    ClosingShadow {
        split: ViewerSplitGeometry,
        snapshot: Box<ViewerState>,
        progress: Spring1D,
    },
}

impl ViewerAnim {
    #[must_use]
    pub fn is_animating(&self) -> bool {
        match self {
            Self::Opening { progress, .. } => !progress.is_settled(),
            Self::ClosingShadow { .. } => true,
            Self::Uninitialized | Self::Closed | Self::Open { .. } => false,
        }
    }

    pub fn snap(&mut self) {
        *self = match std::mem::take(self) {
            Self::Uninitialized => Self::Uninitialized,
            Self::Closed | Self::ClosingShadow { .. } => Self::Closed,
            Self::Opening { last_split, .. } | Self::Open { last_split } => {
                Self::Open { last_split }
            }
        };
    }

    pub fn step(&mut self, dt: f32) -> bool {
        match self {
            Self::Opening {
                progress,
                last_split,
            } => {
                if progress.step(dt) {
                    true
                } else {
                    let split = *last_split;
                    *self = Self::Open { last_split: split };
                    false
                }
            }
            Self::ClosingShadow { progress, .. } => {
                if progress.step(dt) && progress.value > 0.005 {
                    true
                } else {
                    *self = Self::Closed;
                    false
                }
            }
            Self::Uninitialized | Self::Closed | Self::Open { .. } => false,
        }
    }

    /// Transitions an open viewer into a non-blocking slide-out fade shadow (or `Closed` if no split).
    pub fn begin_close(&mut self, snapshot: ViewerState) {
        let (start_p, last_split) = match *self {
            Self::Opening {
                progress,
                last_split,
            } => (progress.value.clamp(0.05, 1.0), last_split),
            Self::Open { last_split } => (1.0, last_split),
            Self::Uninitialized | Self::Closed | Self::ClosingShadow { .. } => {
                *self = Self::Closed;
                return;
            }
        };
        if let Some(split) = last_split {
            *self = Self::ClosingShadow {
                split,
                snapshot: Box::new(snapshot),
                progress: Spring1D::transition_from(start_p, 0.0),
            };
        } else {
            *self = Self::Closed;
        }
    }

    /// Synchronizes viewer animation state before rendering and returns current open progress (`0..=1`).
    pub fn sync_open(
        &mut self,
        viewer_open: bool,
        target_split: Option<ViewerSplitGeometry>,
    ) -> f32 {
        if !viewer_open {
            match self {
                Self::Uninitialized => *self = Self::Closed,
                Self::Opening { .. } | Self::Open { .. } => *self = Self::Closed,
                Self::Closed | Self::ClosingShadow { .. } => {}
            }
            return 0.0;
        }

        match self {
            Self::Uninitialized => {
                *self = Self::Open {
                    last_split: target_split,
                };
                1.0
            }
            Self::Open { last_split } => {
                if target_split.is_some() {
                    *last_split = target_split;
                }
                1.0
            }
            Self::Opening {
                progress,
                last_split,
            } => {
                if target_split.is_some() {
                    *last_split = target_split;
                }
                progress.value.clamp(0.0, 1.0)
            }
            Self::Closed => {
                let progress = Spring1D::transition_from(0.05, 1.0);
                let vp = progress.value.clamp(0.0, 1.0);
                *self = Self::Opening {
                    progress,
                    last_split: target_split,
                };
                vp
            }
            Self::ClosingShadow { progress, .. } => {
                let start = progress.value.clamp(0.05, 1.0);
                let next = Spring1D::transition_from(start, 1.0);
                let vp = next.value.clamp(0.0, 1.0);
                *self = Self::Opening {
                    progress: next,
                    last_split: target_split,
                };
                vp
            }
        }
    }

    #[must_use]
    pub fn closing_shadow(&self) -> Option<(&ViewerSplitGeometry, &ViewerState, f32)> {
        match self {
            Self::ClosingShadow {
                split,
                snapshot,
                progress,
            } => Some((split, snapshot, progress.value.clamp(0.0, 1.0))),
            _ => None,
        }
    }
}

/// Explicit FSM for centered modal open/close animation.
///
/// Closing a modal mid-open immediately consumes `Opening(Spring1D)` into `ClosingShadow`,
/// eliminating the stale `modal_open_progress` spring leak after early close.
#[derive(Default)]
pub(crate) enum ModalAnim {
    #[default]
    Idle,
    Opening(Spring1D),
    ClosingShadow {
        modal: Box<ModalState>,
        progress: Spring1D,
    },
}

impl ModalAnim {
    #[must_use]
    pub fn is_animating(&self) -> bool {
        match self {
            Self::Opening(sp) => !sp.is_settled(),
            Self::ClosingShadow { .. } => true,
            Self::Idle => false,
        }
    }

    pub fn begin_open(&mut self) {
        *self = Self::Opening(Spring1D::transition_from(0.05, 1.0));
    }

    pub fn begin_close(&mut self, closed: ModalState) {
        let start_p = match self {
            Self::Opening(sp) => sp.value.clamp(0.05, 1.0),
            Self::Idle | Self::ClosingShadow { .. } => 1.0,
        };
        *self = Self::ClosingShadow {
            modal: Box::new(closed),
            progress: Spring1D::transition_from(start_p, 0.0),
        };
    }

    #[must_use]
    pub fn open_progress(&self) -> f32 {
        match self {
            Self::Opening(sp) => sp.value.clamp(0.05, 1.0),
            Self::Idle | Self::ClosingShadow { .. } => 1.0,
        }
    }

    #[must_use]
    pub fn closing_shadow(&self) -> Option<(&ModalState, f32)> {
        match self {
            Self::ClosingShadow { modal, progress } => {
                Some((modal, progress.value.clamp(0.0, 1.0)))
            }
            Self::Idle | Self::Opening(_) => None,
        }
    }

    pub fn snap(&mut self) {
        *self = Self::Idle;
    }

    pub fn step(&mut self, dt: f32) -> bool {
        match self {
            Self::Opening(sp) => {
                if sp.step(dt) {
                    true
                } else {
                    *self = Self::Idle;
                    false
                }
            }
            Self::ClosingShadow { progress, .. } => {
                if progress.step(dt) && progress.value > 0.005 {
                    true
                } else {
                    *self = Self::Idle;
                    false
                }
            }
            Self::Idle => false,
        }
    }
}

/// Explicit clock state coupled strictly to active animation stepping.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum AnimClock {
    #[default]
    Idle,
    Running {
        last_tick: Instant,
    },
}

impl AnimClock {
    pub fn advance(&mut self, now: Instant) -> f32 {
        let dt = match *self {
            Self::Running { last_tick } => now
                .saturating_duration_since(last_tick)
                .as_secs_f32()
                .clamp(0.0, 0.05),
            Self::Idle => 1.0 / 120.0,
        };
        *self = Self::Running { last_tick: now };
        dt
    }

    pub fn stop(&mut self) {
        *self = Self::Idle;
    }
}

/// Complete UI chrome animation state owned by [`crate::UiTree`], composed from 5 explicit FSMs.
#[derive(Default)]
pub(crate) struct UiAnimationState {
    pub active_border: ActiveBorderAnim,
    pub sidebar: SidebarAnim,
    pub viewer: ViewerAnim,
    pub modal: ModalAnim,
    pub clock: AnimClock,
}

impl UiAnimationState {
    #[must_use]
    pub fn is_layout_animating(&self) -> bool {
        self.sidebar.is_layout_animating() || self.viewer.is_animating()
    }

    #[must_use]
    pub fn has_active_animations(&self) -> bool {
        self.active_border.is_animating()
            || self.sidebar.is_animating()
            || self.viewer.is_animating()
            || self.modal.is_animating()
    }

    pub fn snap_all(&mut self) {
        self.active_border.snap();
        self.sidebar.snap();
        self.viewer.snap();
        self.modal.snap();
        self.clock.stop();
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        if !self.has_active_animations() {
            self.clock.stop();
            return false;
        }
        let dt = self.clock.advance(now);

        let mut active = false;
        active |= self.active_border.step(dt);
        active |= self.sidebar.step(dt);
        active |= self.viewer.step(dt);
        active |= self.modal.step(dt);

        if !active {
            self.clock.stop();
        }
        true
    }
}
