//! Pure logical-coordinate layout and pointer hit-testing for greeter controls.
//!
//! All coordinates are in Wayland logical surface space (matching `wl_pointer` events), so
//! fractional scaling (`1.0x`, `1.25x`, `1.5x`, `2.0x`, etc.) works identically without distortion.

use std::time::Instant;

use smithay::utils::{Logical, Point, Rectangle, Size};
use swayward_ui::config::{HAlign, VAlign};

use crate::config::{Config, PowerPosition, SelectorStyle};
use crate::ui::state::{GreeterState, UiAction};

/// Margin between the power bar / banners and viewport edges (logical px).
pub const EDGE_MARGIN: f64 = 24.0;

/// Horizontal gap between adjacent power bar buttons (logical px).
pub const POWER_BUTTON_GAP: f64 = 8.0;

/// Padding inside power buttons (horizontal, vertical) in logical px.
pub const POWER_BUTTON_PAD: (f64, f64) = (14.0, 7.0);

/// Padding inside status / error banners (horizontal, vertical) in logical px.
pub const BANNER_PAD: (f64, f64) = (16.0, 10.0);

/// Vertical gap between error and status banners when both are visible (logical px).
pub const BANNER_GAP: f64 = 8.0;

/// Interactive target hit by a logical pointer coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    InputField,
    UserPill,
    SessionPill,
    PowerButton(usize),
}

/// Cursor shape hint for `wp-cursor-shape-v1` (or `wl_cursor_theme` fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Default,
    Pointer,
    Text,
}

/// Optional Pango-measured logical text sizes passed from the renderer so box sizes hug the
/// actual rasterized text. When `None`, deterministic pure estimates are used.
#[derive(Debug, Clone, Default)]
pub struct MeasuredSizes {
    pub user_text: Option<Size<f64, Logical>>,
    pub session_text: Option<Size<f64, Logical>>,
    pub power_texts: Vec<Option<Size<f64, Logical>>>,
    pub error_text: Option<Size<f64, Logical>>,
    pub status_text: Option<Size<f64, Logical>>,
}

/// Logical bounding rectangles of all greeter controls for a single frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ControlsLayout {
    pub input_field: Option<Rectangle<f64, Logical>>,
    pub user_pill: Option<Rectangle<f64, Logical>>,
    pub session_pill: Option<Rectangle<f64, Logical>>,
    pub power_buttons: Vec<Rectangle<f64, Logical>>,
    pub error_banner: Option<Rectangle<f64, Logical>>,
    pub status_banner: Option<Rectangle<f64, Logical>>,
}

impl ControlsLayout {
    /// Compute logical layout using pure text-size estimates (no Pango/GLES required).
    #[cfg(test)]
    pub fn compute(
        viewport_logical: Size<f64, Logical>,
        config: &Config,
        state: &GreeterState,
        input_field_rect: Option<Rectangle<f64, Logical>>,
    ) -> Self {
        Self::compute_with_sizes(
            viewport_logical,
            config,
            state,
            input_field_rect,
            &MeasuredSizes::default(),
        )
    }

    /// Compute logical layout using optional Pango-measured logical text sizes.
    pub fn compute_with_sizes(
        viewport: Size<f64, Logical>,
        config: &Config,
        state: &GreeterState,
        input_field_rect: Option<Rectangle<f64, Logical>>,
        measured: &MeasuredSizes,
    ) -> Self {
        let user_pill = state.show_user_pill().then(|| {
            let text_size = measured.user_text.unwrap_or_else(|| {
                estimate_text_size(state.user_pill_label(), &config.user_selector.font)
            });
            place_pill(&config.user_selector, text_size, viewport)
        });

        let session_pill = state.session_pill_label().map(|label| {
            let text_size = measured
                .session_text
                .unwrap_or_else(|| estimate_text_size(label, &config.session_selector.font));
            place_pill(&config.session_selector, text_size, viewport)
        });

        let power_buttons = layout_power_bar(viewport, config, state, &measured.power_texts);

        let max_banner_w = (viewport.w - 2.0 * EDGE_MARGIN).clamp(160.0, 720.0);
        let mut banner_y = if matches!(
            config.power.position,
            PowerPosition::TopLeft | PowerPosition::TopCenter | PowerPosition::TopRight
        ) && !power_buttons.is_empty()
        {
            let power_bottom = power_buttons
                .iter()
                .map(|r| r.loc.y + r.size.h)
                .fold(EDGE_MARGIN, f64::max);
            power_bottom + BANNER_GAP
        } else {
            EDGE_MARGIN
        };

        let error_banner = state.effective_error_banner().map(|msg| {
            let text_size = measured
                .error_text
                .unwrap_or_else(|| estimate_text_size(msg, "Sans 12"));
            let w = (text_size.w + 2.0 * BANNER_PAD.0).min(max_banner_w);
            let h = text_size.h + 2.0 * BANNER_PAD.1;
            let rect = Rectangle::new(
                Point::from(((viewport.w - w) / 2.0, banner_y)),
                Size::from((w, h)),
            );
            banner_y += h + BANNER_GAP;
            rect
        });

        let status_banner = state.status_banner.as_deref().map(|msg| {
            let text_size = measured
                .status_text
                .unwrap_or_else(|| estimate_text_size(msg, "Sans 12"));
            let w = (text_size.w + 2.0 * BANNER_PAD.0).min(max_banner_w);
            let h = text_size.h + 2.0 * BANNER_PAD.1;
            Rectangle::new(
                Point::from(((viewport.w - w) / 2.0, banner_y)),
                Size::from((w, h)),
            )
        });

        Self {
            input_field: input_field_rect,
            user_pill,
            session_pill,
            power_buttons,
            error_banner,
            status_banner,
        }
    }

    /// Hit-test a pointer coordinate in logical surface coordinates.
    pub fn hit_test(&self, point: Point<f64, Logical>) -> Option<HitTarget> {
        // Banners render on top of all controls and block pointer clicks from falling through
        // to anything occluded beneath them.
        if let Some(rect) = self.error_banner {
            if rect_contains(rect, point) {
                return None;
            }
        }
        if let Some(rect) = self.status_banner {
            if rect_contains(rect, point) {
                return None;
            }
        }
        for (i, rect) in self.power_buttons.iter().enumerate() {
            if rect_contains(*rect, point) {
                return Some(HitTarget::PowerButton(i));
            }
        }
        if let Some(rect) = self.user_pill {
            if rect_contains(rect, point) {
                return Some(HitTarget::UserPill);
            }
        }
        if let Some(rect) = self.session_pill {
            if rect_contains(rect, point) {
                return Some(HitTarget::SessionPill);
            }
        }
        if let Some(rect) = self.input_field {
            if rect_contains(rect, point) {
                return Some(HitTarget::InputField);
            }
        }
        None
    }

    /// Cursor shape to display at logical coordinate `point`.
    pub fn cursor_kind(&self, point: Point<f64, Logical>) -> CursorKind {
        match self.hit_test(point) {
            Some(HitTarget::InputField) => CursorKind::Text,
            Some(HitTarget::UserPill | HitTarget::SessionPill | HitTarget::PowerButton(_)) => {
                CursorKind::Pointer
            }
            None => CursorKind::Default,
        }
    }
}

impl GreeterState {
    /// Handle a primary pointer click at logical coordinate `point`.
    pub fn on_pointer_click(
        &mut self,
        layout: &ControlsLayout,
        point: Point<f64, Logical>,
        now: Instant,
    ) -> UiAction {
        if self.auth == swayward_ui::state::AuthState::Validating {
            return UiAction::None;
        }
        match layout.hit_test(point) {
            Some(HitTarget::InputField) => self.focus_input(),
            Some(HitTarget::UserPill) => self.activate_user_pill(),
            Some(HitTarget::SessionPill) => self.activate_session_pill(),
            Some(HitTarget::PowerButton(idx)) => self.activate_power_button(idx, now),
            None => self.clear_pending_power_confirm(),
        }
    }

    /// Handle a pointer scroll wheel event at logical coordinate `point`.
    /// Non-zero `delta` over `UserPill` or `SessionPill` cycles forward (`delta > 0`) or
    /// backward (`delta < 0`).
    pub fn on_pointer_scroll(
        &mut self,
        layout: &ControlsLayout,
        point: Point<f64, Logical>,
        delta: f64,
    ) -> UiAction {
        if self.auth == swayward_ui::state::AuthState::Validating {
            return UiAction::None;
        }
        if delta == 0.0 || !delta.is_finite() {
            return UiAction::None;
        }
        let step = if delta > 0.0 { 1 } else { -1 };
        match layout.hit_test(point) {
            Some(HitTarget::UserPill) => self.cycle_user(step),
            Some(HitTarget::SessionPill) => self.cycle_session(step),
            _ => UiAction::None,
        }
    }
}

/// Place a box of `item` size inside `viewport` using `swayward-ui`'s hyprlock alignment
/// convention (positive `position.1` moves UP).
pub fn place_aligned(
    halign: HAlign,
    valign: VAlign,
    position: (f64, f64),
    item: Size<f64, Logical>,
    viewport: Size<f64, Logical>,
) -> Point<f64, Logical> {
    let x = match halign {
        HAlign::Left => position.0,
        HAlign::Center => (viewport.w - item.w) / 2.0 + position.0,
        HAlign::Right => viewport.w - item.w + position.0,
        HAlign::None => position.0,
    };
    let y = match valign {
        VAlign::Top => -position.1,
        VAlign::Center => (viewport.h - item.h) / 2.0 - position.1,
        VAlign::Bottom | VAlign::None => viewport.h - item.h - position.1,
    };
    Point::from((x, y))
}

fn place_pill(
    style: &SelectorStyle,
    text_size: Size<f64, Logical>,
    viewport: Size<f64, Logical>,
) -> Rectangle<f64, Logical> {
    let hpad = (style.padding * 1.75).max(8.0);
    let vpad = (style.padding * 0.75).max(4.0);
    let size = Size::<f64, Logical>::from((
        (text_size.w + 2.0 * hpad).max(96.0),
        (text_size.h + 2.0 * vpad).max(28.0),
    ));
    let loc = place_aligned(style.halign, style.valign, style.position, size, viewport);
    Rectangle::new(loc, size)
}

fn layout_power_bar(
    viewport: Size<f64, Logical>,
    config: &Config,
    state: &GreeterState,
    measured: &[Option<Size<f64, Logical>>],
) -> Vec<Rectangle<f64, Logical>> {
    if state.power_actions.is_empty() {
        return Vec::new();
    }

    let sizes: Vec<Size<f64, Logical>> = state
        .power_actions
        .iter()
        .enumerate()
        .map(|(i, _)| {
            let label = state.power_button_label(i).unwrap_or("");
            let ts = measured
                .get(i)
                .copied()
                .flatten()
                .unwrap_or_else(|| estimate_text_size(label, "Sans 12"));
            Size::from((
                (ts.w + 2.0 * POWER_BUTTON_PAD.0).max(80.0),
                (ts.h + 2.0 * POWER_BUTTON_PAD.1).max(30.0),
            ))
        })
        .collect();

    let total_w: f64 = sizes.iter().map(|s| s.w).sum::<f64>()
        + POWER_BUTTON_GAP * (sizes.len().saturating_sub(1) as f64);
    let row_h = sizes.iter().map(|s| s.h).fold(0.0_f64, f64::max);

    let start_x = match config.power.position {
        PowerPosition::TopLeft | PowerPosition::BottomLeft => EDGE_MARGIN,
        PowerPosition::TopCenter | PowerPosition::BottomCenter => (viewport.w - total_w) / 2.0,
        PowerPosition::TopRight | PowerPosition::BottomRight => viewport.w - EDGE_MARGIN - total_w,
    };
    let start_y = match config.power.position {
        PowerPosition::TopLeft | PowerPosition::TopCenter | PowerPosition::TopRight => EDGE_MARGIN,
        PowerPosition::BottomLeft | PowerPosition::BottomCenter | PowerPosition::BottomRight => {
            viewport.h - EDGE_MARGIN - row_h
        }
    };

    let mut x = start_x;
    let mut rects = Vec::with_capacity(sizes.len());
    for s in sizes {
        let y = start_y + (row_h - s.h) / 2.0;
        rects.push(Rectangle::new(Point::from((x, y)), s));
        x += s.w + POWER_BUTTON_GAP;
    }
    rects
}

/// Pure text size estimate from font description string (e.g. `"Sans 13"`) and text content.
pub fn estimate_text_size(text: &str, font: &str) -> Size<f64, Logical> {
    let pt = parse_font_size(font).unwrap_or(13.0);
    let lines: Vec<&str> = text.lines().collect();
    let line_count = lines.len().max(1) as f64;
    let max_chars = lines
        .iter()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(0)
        .max(1) as f64;
    let w = max_chars * pt * 0.62;
    let h = line_count * pt * 1.35;
    Size::from((w, h))
}

fn parse_font_size(font: &str) -> Option<f64> {
    font.split_whitespace()
        .rev()
        .find_map(|tok| tok.parse::<f64>().ok())
        .filter(|&s| s > 0.0 && s.is_finite())
}

fn rect_contains(rect: Rectangle<f64, Logical>, pt: Point<f64, Logical>) -> bool {
    pt.x >= rect.loc.x
        && pt.x < rect.loc.x + rect.size.w
        && pt.y >= rect.loc.y
        && pt.y < rect.loc.y + rect.size.h
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::power::PowerAction;
    use crate::sessions::Session;
    use crate::state_file::PersistedState;
    use crate::ui::state::{FocusTarget, InputMode, OTHER_USER_LABEL};
    use crate::users::UserEntry;

    fn sample_state_and_config() -> (Config, GreeterState) {
        let mut cfg = Config::default();
        cfg.power.confirm = true;
        let users = vec![
            UserEntry {
                username: "alice".into(),
                display_name: "Alice".into(),
                uid: 1000,
                home: PathBuf::from("/home/alice"),
                shell: PathBuf::from("/bin/bash"),
            },
            UserEntry {
                username: "bob".into(),
                display_name: "Bob".into(),
                uid: 1001,
                home: PathBuf::from("/home/bob"),
                shell: PathBuf::from("/bin/bash"),
            },
        ];
        let sessions = vec![
            Session {
                id: "swayward.desktop".into(),
                name: "Swayward".into(),
                cmd: vec!["swayward".into()],
                env: vec![],
                desktop_names: vec![],
            },
            Session {
                id: "niri.desktop".into(),
                name: "Niri".into(),
                cmd: vec!["niri".into()],
                env: vec![],
                desktop_names: vec![],
            },
        ];
        let power = vec![
            PowerAction::Suspend,
            PowerAction::Reboot,
            PowerAction::Poweroff,
        ];
        let st = GreeterState::new(
            &cfg,
            &PersistedState::default(),
            users,
            sessions,
            power,
            None,
        );
        (cfg, st)
    }

    fn center(r: Rectangle<f64, Logical>) -> Point<f64, Logical> {
        Point::from((r.loc.x + r.size.w / 2.0, r.loc.y + r.size.h / 2.0))
    }

    #[test]
    fn hit_testing_is_invariant_across_fractional_scales() {
        let (cfg, st) = sample_state_and_config();
        // Same physical 2560x1440 monitor at 1.0x, 1.25x, 1.5x, 2.0x fractional scales.
        for scale in [1.0_f64, 1.25, 1.5, 2.0] {
            let viewport = Size::<f64, Logical>::from((2560.0 / scale, 1440.0 / scale));
            let input_rect = Rectangle::new(
                Point::from(((viewport.w - 300.0) / 2.0, (viewport.h - 50.0) / 2.0)),
                Size::from((300.0, 50.0)),
            );
            let layout = ControlsLayout::compute(viewport, &cfg, &st, Some(input_rect));

            let user_rect = layout.user_pill.expect("user pill present");
            let session_rect = layout.session_pill.expect("session pill present");
            assert_eq!(layout.power_buttons.len(), 3);

            // Simulate physical pointer coordinates converted back to logical space (phys / scale).
            let check = |r: Rectangle<f64, Logical>, expected: HitTarget, cursor: CursorKind| {
                let c = center(r);
                let phys_x = c.x * scale;
                let phys_y = c.y * scale;
                let logical_pt = Point::<f64, Logical>::from((phys_x / scale, phys_y / scale));
                assert_eq!(layout.hit_test(logical_pt), Some(expected), "scale={scale}");
                assert_eq!(layout.cursor_kind(logical_pt), cursor, "scale={scale}");
            };

            check(input_rect, HitTarget::InputField, CursorKind::Text);
            check(user_rect, HitTarget::UserPill, CursorKind::Pointer);
            check(session_rect, HitTarget::SessionPill, CursorKind::Pointer);
            for (i, &pr) in layout.power_buttons.iter().enumerate() {
                check(pr, HitTarget::PowerButton(i), CursorKind::Pointer);
            }

            // Empty corner returns None / Default.
            let empty = Point::<f64, Logical>::from((5.0, 5.0));
            assert_eq!(layout.hit_test(empty), None);
            assert_eq!(layout.cursor_kind(empty), CursorKind::Default);
        }
    }

    #[test]
    fn pointer_click_and_scroll_drive_state() {
        let (cfg, mut st) = sample_state_and_config();
        let viewport = Size::<f64, Logical>::from((1920.0, 1080.0));
        let input_rect = Rectangle::new(Point::from((810.0, 515.0)), Size::from((300.0, 50.0)));
        let layout = ControlsLayout::compute(viewport, &cfg, &st, Some(input_rect));
        let now = Instant::now();

        let user_pt = center(layout.user_pill.unwrap());
        let session_pt = center(layout.session_pill.unwrap());
        let reboot_pt = center(layout.power_buttons[1]);
        let input_pt = center(input_rect);

        // Click UserPill -> bob -> Other... -> enters ManualUsername.
        assert!(matches!(
            st.on_pointer_click(&layout, user_pt, now),
            UiAction::UserChanged { ref username } if username == "bob"
        ));
        assert_eq!(st.focus, FocusTarget::UserPill);

        assert!(matches!(
            st.on_pointer_click(&layout, user_pt, now),
            UiAction::Redraw
        ));
        assert_eq!(st.user_pill_label(), OTHER_USER_LABEL);

        assert!(matches!(
            st.on_pointer_click(&layout, user_pt, now),
            UiAction::Redraw
        ));
        assert_eq!(st.input_mode, InputMode::ManualUsername);
        assert_eq!(st.focus, FocusTarget::Input);

        // Scroll over UserPill cycles back to alice.
        st.on_pointer_scroll(&layout, user_pt, 1.0);
        assert_eq!(st.current_username(), Some("alice"));

        // Click & scroll over SessionPill.
        st.on_pointer_click(&layout, session_pt, now);
        assert_eq!(st.session_pill_label(), Some("Niri"));
        st.on_pointer_scroll(&layout, session_pt, -1.0);
        assert_eq!(st.session_pill_label(), Some("Swayward"));

        // Click PowerButton(1) twice -> arms then fires Reboot.
        assert!(matches!(
            st.on_pointer_click(&layout, reboot_pt, now),
            UiAction::Redraw
        ));
        assert_eq!(st.power_button_label(1), Some("Reboot?"));
        assert!(matches!(
            st.on_pointer_click(&layout, reboot_pt, now),
            UiAction::RunPower(PowerAction::Reboot)
        ));

        // Click InputField focuses Input.
        st.on_pointer_click(&layout, input_pt, now);
        assert_eq!(st.focus, FocusTarget::Input);
    }

    #[test]
    fn power_bar_anchors_at_all_positions() {
        let (mut cfg, st) = sample_state_and_config();
        let viewport = Size::<f64, Logical>::from((1280.0, 720.0));

        for pos in [
            PowerPosition::TopLeft,
            PowerPosition::TopCenter,
            PowerPosition::TopRight,
            PowerPosition::BottomLeft,
            PowerPosition::BottomCenter,
            PowerPosition::BottomRight,
        ] {
            cfg.power.position = pos;
            let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
            assert_eq!(layout.power_buttons.len(), 3);
            let first = layout.power_buttons[0];
            let last = *layout.power_buttons.last().unwrap();
            assert!(first.loc.x >= 0.0 && last.loc.x + last.size.w <= viewport.w);
            assert!(first.loc.y >= 0.0 && first.loc.y + first.size.h <= viewport.h);
        }
    }

    #[test]
    fn pointer_click_and_scroll_gated_during_validation() {
        let (cfg, mut st) = sample_state_and_config();
        let viewport = Size::<f64, Logical>::from((1920.0, 1080.0));
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let now = Instant::now();

        st.auth = swayward_ui::state::AuthState::Validating;
        let user_pt = center(layout.user_pill.unwrap());
        let session_pt = center(layout.session_pill.unwrap());

        assert!(matches!(
            st.on_pointer_click(&layout, user_pt, now),
            UiAction::None
        ));
        assert!(matches!(
            st.on_pointer_click(&layout, session_pt, now),
            UiAction::None
        ));
        assert!(matches!(
            st.on_pointer_scroll(&layout, user_pt, 1.0),
            UiAction::None
        ));
        assert!(matches!(
            st.on_pointer_scroll(&layout, session_pt, 1.0),
            UiAction::None
        ));
        assert_eq!(st.current_username(), Some("alice"));
        assert_eq!(st.session_pill_label(), Some("Swayward"));
    }

    #[test]
    fn banner_does_not_overlap_top_center_power_bar_and_blocks_hit_test() {
        let (mut cfg, mut st) = sample_state_and_config();
        cfg.power.position = PowerPosition::TopCenter;
        st.error_banner = Some("Config error: bad syntax".into());
        st.status_banner = Some("Waiting for fingerprint...".into());

        let viewport = Size::<f64, Logical>::from((1280.0, 720.0));
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);

        let err_rect = layout.error_banner.expect("error banner present");
        let status_rect = layout.status_banner.expect("status banner present");
        let power_bottom = layout
            .power_buttons
            .iter()
            .map(|r| r.loc.y + r.size.h)
            .fold(0.0_f64, f64::max);

        // Error banner is positioned cleanly below the TopCenter power bar.
        assert!(
            err_rect.loc.y >= power_bottom + BANNER_GAP - 1e-9,
            "banner y={} overlaps TopCenter power bar bottom={}",
            err_rect.loc.y,
            power_bottom
        );
        assert!(status_rect.loc.y >= err_rect.loc.y + err_rect.size.h);

        // Even if a banner rect explicitly overlaps a power button, hit_test blocks click-through.
        let mut occluded = layout.clone();
        occluded.error_banner = Some(layout.power_buttons[0]);
        assert_eq!(occluded.hit_test(center(layout.power_buttons[0])), None);
    }

    #[test]
    fn banner_does_not_overlap_top_corner_power_bar_on_narrow_screen() {
        let (mut cfg, mut st) = sample_state_and_config();
        st.error_banner = Some(
            "Config error in /etc/swaywardgreet/config.kdl: unexpected token near line 42 column 18"
                .into(),
        );
        let viewport = Size::<f64, Logical>::from((1024.0, 768.0));

        for pos in [PowerPosition::TopLeft, PowerPosition::TopRight] {
            cfg.power.position = pos;
            let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
            let err_rect = layout.error_banner.expect("error banner present");
            let power_bottom = layout
                .power_buttons
                .iter()
                .map(|r| r.loc.y + r.size.h)
                .fold(0.0_f64, f64::max);
            assert!(
                err_rect.loc.y >= power_bottom + BANNER_GAP - 1e-9,
                "pos={pos:?}: banner y={} overlaps power bar bottom={}",
                err_rect.loc.y,
                power_bottom
            );
            // Every power button remains directly clickable.
            for (i, &btn) in layout.power_buttons.iter().enumerate() {
                assert_eq!(
                    layout.hit_test(center(btn)),
                    Some(HitTarget::PowerButton(i))
                );
            }
        }
    }
}
