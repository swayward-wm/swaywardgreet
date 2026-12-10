//! Pure logical-coordinate layout and pointer hit-testing for greeter controls.
//!
//! All coordinates are in Wayland logical surface space (matching `wl_pointer` events), so
//! fractional scaling (`1.0x`, `1.25x`, `1.5x`, `2.0x`, etc.) works identically without distortion.

use std::time::Instant;

use smithay::utils::{Logical, Point, Rectangle, Size};
use swayward_ui::config::{HAlign, VAlign};

use crate::config::{Config, PowerPosition, SelectorStyle};
use crate::ui::state::{power_kind_from_action, DropdownKind, GreeterState, UiAction};

/// Margin between banners and viewport edges (logical px).
pub const EDGE_MARGIN: f64 = 24.0;

/// Width reserved for the selector chevron, including the gap before it, scaled to font size.
pub fn selector_chevron_slot(style: &SelectorStyle) -> f64 {
    if style.chevron.is_empty() {
        return 0.0;
    }
    let pt = style
        .chevron_font
        .as_deref()
        .and_then(parse_font_size)
        .or_else(|| parse_font_size(&style.font).map(|p| (p * 0.85).max(12.0)))
        .unwrap_or(12.0);
    (pt * 1.5).max(18.0)
}

/// Effective Pango font for a selector's chevron.
pub fn selector_chevron_font(style: &SelectorStyle) -> String {
    if let Some(ref f) = style.chevron_font {
        return f.clone();
    }
    match parse_font_size(&style.font) {
        Some(pt) => format!("Sans {}", (pt * 0.85).round().max(12.0) as u32),
        None => "Sans 12".to_owned(),
    }
}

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
    DropdownItem(DropdownKind, usize),
    DropdownPanel,
    PowerButton(usize),
}

/// Logical geometry of an open selector dropdown popup.
#[derive(Debug, Clone, PartialEq)]
pub struct DropdownLayout {
    pub kind: DropdownKind,
    pub panel: Rectangle<f64, Logical>,
    pub items: Vec<Rectangle<f64, Logical>>,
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
    pub dropdown_items: Vec<Option<Size<f64, Logical>>>,
    pub power_texts: Vec<Option<Size<f64, Logical>>>,
    pub power_confirm_texts: Vec<Option<Size<f64, Logical>>>,
    pub error_text: Option<Size<f64, Logical>>,
    pub status_text: Option<Size<f64, Logical>>,
}

/// Logical bounding rectangles of all greeter controls for a single frame.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ControlsLayout {
    pub input_field: Option<Rectangle<f64, Logical>>,
    pub user_pill: Option<Rectangle<f64, Logical>>,
    pub session_pill: Option<Rectangle<f64, Logical>>,
    pub dropdown: Option<DropdownLayout>,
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
            let label = state.user_pill_display();
            let text_size = measured
                .user_text
                .unwrap_or_else(|| estimate_text_size(&label, &config.user_selector.font));
            let show_chevron = state.user_pill_has_dropdown() && !state.user_pill_is_editing();
            place_pill(&config.user_selector, text_size, show_chevron, viewport)
        });

        let session_pill = state.session_pill_label().map(|label| {
            let text_size = measured
                .session_text
                .unwrap_or_else(|| estimate_text_size(label, &config.session_selector.font));
            place_pill(&config.session_selector, text_size, true, viewport)
        });

        let dropdown = state.open_dropdown.and_then(|kind| {
            let (anchor, style) = match kind {
                DropdownKind::User => (user_pill?, &config.user_selector),
                DropdownKind::Session => (session_pill?, &config.session_selector),
            };
            layout_dropdown(
                kind,
                anchor,
                style,
                &state.dropdown_items(kind),
                &measured.dropdown_items,
                viewport,
            )
        });

        let power_buttons = layout_power_bar(
            viewport,
            config,
            state,
            &measured.power_texts,
            &measured.power_confirm_texts,
        );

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

        let input_field = input_field_rect.or_else(|| ring_indicator_rect(config, viewport));
        Self {
            input_field,
            user_pill,
            session_pill,
            dropdown,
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
        // Open dropdown popup floats above pills and power buttons.
        if let Some(ref dd) = self.dropdown {
            for (i, rect) in dd.items.iter().enumerate() {
                if rect_contains(*rect, point) {
                    return Some(HitTarget::DropdownItem(dd.kind, i));
                }
            }
            if rect_contains(dd.panel, point) {
                return Some(HitTarget::DropdownPanel);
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
    pub fn cursor_kind(&self, point: Point<f64, Logical>, user_pill_editing: bool) -> CursorKind {
        match self.hit_test(point) {
            Some(HitTarget::InputField) => CursorKind::Text,
            Some(HitTarget::UserPill) if user_pill_editing => CursorKind::Text,
            Some(
                HitTarget::UserPill
                | HitTarget::SessionPill
                | HitTarget::DropdownItem(_, _)
                | HitTarget::PowerButton(_),
            ) => CursorKind::Pointer,
            Some(HitTarget::DropdownPanel) | None => CursorKind::Default,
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
            Some(HitTarget::DropdownItem(kind, idx)) => self.select_dropdown_item(kind, idx),
            Some(HitTarget::DropdownPanel) => UiAction::None,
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
    show_chevron: bool,
    viewport: Size<f64, Logical>,
) -> Rectangle<f64, Logical> {
    let hpad = (style.padding * 1.75).max(8.0);
    let vpad = (style.padding * 0.75).max(4.0);
    let chevron_slot = if show_chevron {
        selector_chevron_slot(style)
    } else {
        0.0
    };
    let size = Size::<f64, Logical>::from((
        (text_size.w + chevron_slot + 2.0 * hpad).max(style.min_width),
        (text_size.h + 2.0 * vpad).max(36.0),
    ));
    let loc = place_aligned(style.halign, style.valign, style.position, size, viewport);
    Rectangle::new(loc, size)
}

fn layout_dropdown(
    kind: DropdownKind,
    anchor: Rectangle<f64, Logical>,
    style: &SelectorStyle,
    labels: &[String],
    measured: &[Option<Size<f64, Logical>>],
    viewport: Size<f64, Logical>,
) -> Option<DropdownLayout> {
    if labels.is_empty() {
        return None;
    }
    let outer_pad = (style.padding * 0.5).clamp(4.0, 12.0);
    let item_hpad = (style.padding * 1.25).max(10.0);
    let item_vpad = (style.padding * 0.55).max(5.0);
    let item_gap = 2.0;

    let item_sizes: Vec<Size<f64, Logical>> = labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let ts = measured
                .get(i)
                .copied()
                .flatten()
                .unwrap_or_else(|| estimate_text_size(label, &style.font));
            Size::from((ts.w + 2.0 * item_hpad, (ts.h + 2.0 * item_vpad).max(32.0)))
        })
        .collect();

    let content_w = item_sizes
        .iter()
        .map(|s| s.w)
        .fold(anchor.size.w - 2.0 * outer_pad, f64::max);
    let panel_w = (content_w + 2.0 * outer_pad).min((viewport.w - 2.0 * EDGE_MARGIN).max(112.0));
    let item_w = (panel_w - 2.0 * outer_pad).max(1.0);
    let panel_h = 2.0 * outer_pad
        + item_sizes.iter().map(|s| s.h).sum::<f64>()
        + item_gap * (item_sizes.len().saturating_sub(1) as f64);

    // Center horizontally on the anchor pill, clamped to viewport margins.
    let ideal_x = anchor.loc.x + (anchor.size.w - panel_w) / 2.0;
    let max_x = (viewport.w - EDGE_MARGIN - panel_w).max(EDGE_MARGIN);
    let panel_x = ideal_x.clamp(EDGE_MARGIN, max_x);

    // Open downward if there is room; otherwise flip upward above the anchor pill.
    let below_y = anchor.loc.y + anchor.size.h + style.menu_gap;
    let above_y = anchor.loc.y - style.menu_gap - panel_h;
    let panel_y = if below_y + panel_h <= viewport.h - EDGE_MARGIN || above_y < EDGE_MARGIN {
        below_y.min((viewport.h - EDGE_MARGIN - panel_h).max(EDGE_MARGIN))
    } else {
        above_y
    };

    let panel = Rectangle::new(
        Point::from((panel_x, panel_y)),
        Size::from((panel_w, panel_h)),
    );
    let mut y = panel_y + outer_pad;
    let mut items = Vec::with_capacity(item_sizes.len());
    for s in item_sizes {
        items.push(Rectangle::new(
            Point::from((panel_x + outer_pad, y)),
            Size::from((item_w, s.h)),
        ));
        y += s.h + item_gap;
    }

    Some(DropdownLayout { kind, panel, items })
}

fn layout_power_bar(
    viewport: Size<f64, Logical>,
    config: &Config,
    state: &GreeterState,
    idle_texts: &[Option<Size<f64, Logical>>],
    confirm_texts: &[Option<Size<f64, Logical>>],
) -> Vec<Rectangle<f64, Logical>> {
    if state.power_actions.is_empty() {
        return Vec::new();
    }

    let p = &config.power;
    let (min_w, min_h) = p.size;
    let (pad_x, pad_y) = p.padding;

    let sizes: Vec<Size<f64, Logical>> = state
        .power_actions
        .iter()
        .enumerate()
        .map(|(i, action)| {
            let kind = power_kind_from_action(*action);
            if state.is_power_confirm_pending(i) {
                let label = p.confirm_label_for(kind);
                let ts = confirm_texts
                    .get(i)
                    .copied()
                    .flatten()
                    .unwrap_or_else(|| estimate_text_size(label, &p.confirm_font));
                Size::from((
                    (ts.w + 2.0 * pad_x).max(min_w),
                    (ts.h + 2.0 * pad_y).max(min_h),
                ))
            } else if p.show_labels {
                let label = p.label_for(kind);
                let ts = idle_texts
                    .get(i)
                    .copied()
                    .flatten()
                    .unwrap_or_else(|| estimate_text_size(label, &p.font));
                Size::from((
                    (ts.w + 2.0 * pad_x).max(min_w),
                    (ts.h + 2.0 * pad_y).max(min_h),
                ))
            } else {
                Size::from((min_w, min_h))
            }
        })
        .collect();

    let total_w: f64 =
        sizes.iter().map(|s| s.w).sum::<f64>() + p.gap * (sizes.len().saturating_sub(1) as f64);
    let row_h = sizes.iter().map(|s| s.h).fold(0.0_f64, f64::max);

    let start_x = match p.position {
        PowerPosition::TopLeft | PowerPosition::BottomLeft => p.margin,
        PowerPosition::TopCenter | PowerPosition::BottomCenter => (viewport.w - total_w) / 2.0,
        PowerPosition::TopRight | PowerPosition::BottomRight => viewport.w - p.margin - total_w,
    };
    let start_y = match p.position {
        PowerPosition::TopLeft | PowerPosition::TopCenter | PowerPosition::TopRight => p.margin,
        PowerPosition::BottomLeft | PowerPosition::BottomCenter | PowerPosition::BottomRight => {
            viewport.h - p.margin - row_h
        }
    };

    let mut x = start_x;
    let mut rects = Vec::with_capacity(sizes.len());
    for s in sizes {
        let y = start_y + (row_h - s.h) / 2.0;
        rects.push(Rectangle::new(Point::from((x, y)), s));
        x += s.w + p.gap;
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

fn ring_indicator_rect(
    config: &Config,
    viewport: Size<f64, Logical>,
) -> Option<Rectangle<f64, Logical>> {
    config.widgets.iter().find_map(|w| match w {
        crate::config::Widget::RingIndicator(r) => {
            let diam = (r.radius + r.thickness) * 2.0;
            let size = Size::<f64, Logical>::from((diam, diam));
            let pos = (
                r.common.position.0.resolve(viewport.w),
                r.common.position.1.resolve(viewport.h),
            );
            let loc = place_aligned(r.common.halign, r.common.valign, pos, size, viewport);
            Some(Rectangle::new(loc, size))
        }
        _ => None,
    })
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
    use crate::ui::state::{FocusTarget, InputMode};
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
                assert_eq!(
                    layout.cursor_kind(logical_pt, false),
                    cursor,
                    "scale={scale}"
                );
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
            assert_eq!(layout.cursor_kind(empty, false), CursorKind::Default);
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

        // Click UserPill opens User dropdown; clicking item 1 selects "bob" and returns to Input.
        assert!(matches!(
            st.on_pointer_click(&layout, user_pt, now),
            UiAction::Redraw
        ));
        assert_eq!(st.open_dropdown, Some(DropdownKind::User));
        let dd_layout = ControlsLayout::compute(viewport, &cfg, &st, Some(input_rect));
        let dd = dd_layout.dropdown.as_ref().expect("user dropdown open");
        assert_eq!(dd.items.len(), 3); // alice, bob, Other...
        assert!(matches!(
            st.on_pointer_click(&dd_layout, center(dd.items[1]), now),
            UiAction::UserChanged { ref username } if username == "bob"
        ));
        assert_eq!(st.open_dropdown, None);
        assert_eq!(st.focus, FocusTarget::Input);

        // Open User dropdown again and click "Other..." -> enters ManualUsername inline in
        // UserPill.
        st.on_pointer_click(&layout, user_pt, now);
        let dd_layout = ControlsLayout::compute(viewport, &cfg, &st, Some(input_rect));
        let other_pt = center(dd_layout.dropdown.as_ref().unwrap().items[2]);
        assert!(matches!(
            st.on_pointer_click(&dd_layout, other_pt, now),
            UiAction::Redraw
        ));
        assert_eq!(st.input_mode, InputMode::ManualUsername);
        assert_eq!(st.focus, FocusTarget::UserPill);
        assert_eq!(layout.cursor_kind(user_pt, true), CursorKind::Text);

        // Scroll over UserPill cycles back to alice.
        st.on_pointer_scroll(&layout, user_pt, 1.0);
        assert_eq!(st.current_username(), Some("alice"));

        // Click SessionPill opens Session dropdown; clicking item 1 picks "Niri".
        st.on_pointer_click(&layout, session_pt, now);
        assert_eq!(st.open_dropdown, Some(DropdownKind::Session));
        let sdd_layout = ControlsLayout::compute(viewport, &cfg, &st, Some(input_rect));
        let niri_pt = center(sdd_layout.dropdown.as_ref().unwrap().items[1]);
        st.on_pointer_click(&sdd_layout, niri_pt, now);
        assert_eq!(st.open_dropdown, None);
        assert_eq!(st.session_pill_label(), Some("Niri"));

        // Scroll over closed SessionPill still quick-cycles back to Swayward.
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
