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

/// Minimum height of a dropdown row (logical px) on viewports that can afford it.
pub const MIN_ROW_H: f64 = 32.0;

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
///
/// The panel height is clamped to the viewport, so a list that is taller than the screen is
/// shown as a scrolled window: `items` holds only the rectangles that are actually visible and
/// clickable, starting at item index [`DropdownLayout::first_visible`] of the full list.
#[derive(Debug, Clone, PartialEq)]
pub struct DropdownLayout {
    pub kind: DropdownKind,
    pub panel: Rectangle<f64, Logical>,
    /// Index into the full item list of the first rectangle in `items`.
    pub first_visible: usize,
    /// Number of items in the full list, including the ones scrolled out of view.
    pub total_items: usize,
    /// Rectangles of the visible items, in list order starting at `first_visible`.
    pub items: Vec<Rectangle<f64, Logical>>,
    /// Height of every row in the *full* list, including rows scrolled out of view.
    row_heights: Vec<f64>,
    /// Vertical gap between two consecutive rows.
    row_gap: f64,
    /// Height available for rows inside the panel (panel height minus vertical padding).
    content_h: f64,
}

impl DropdownLayout {
    /// Visible rectangles paired with their index in the full item list.
    pub fn visible_items(
        &self,
    ) -> impl Iterator<Item = (usize, Rectangle<f64, Logical>)> + use<'_> {
        let first = self.first_visible;
        self.items
            .iter()
            .enumerate()
            .map(move |(i, r)| (first + i, *r))
    }

    /// Whether part of the list is scrolled out of view.
    pub fn is_scrollable(&self) -> bool {
        self.items.len() < self.total_items
    }

    /// Number of rows that would actually be visible if the window started at `start`.
    ///
    /// Computed from the real row heights, so it stays correct when rows differ in height.
    pub fn visible_count_at(&self, start: usize) -> usize {
        if start >= self.total_items {
            return 0;
        }
        visible_count_from(&self.row_heights, start, self.content_h, self.row_gap)
    }

    /// Largest valid scroll offset: the first index whose remaining items all fit.
    pub fn max_first_visible(&self) -> usize {
        (0..self.total_items)
            .find(|&s| self.visible_count_at(s) >= self.total_items - s)
            .unwrap_or(0)
    }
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
                state.dropdown_scroll,
                state.dropdown_highlight,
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
            for (idx, rect) in dd.visible_items() {
                if rect_contains(rect, point) {
                    return Some(HitTarget::DropdownItem(dd.kind, idx));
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
        // A multi-detent wheel event carries its full magnitude, so one event moves that many
        // rows instead of a single one.
        let step = delta.round().clamp(-1024.0, 1024.0) as i32;
        let step = match step {
            0 if delta > 0.0 => 1,
            0 => -1,
            s => s,
        };
        match layout.hit_test(point) {
            Some(HitTarget::UserPill) => {
                // Step one detent at a time so Escape-restore snapshots match single-detent
                // cycling when crossing into manual-username entry.
                let mut action = UiAction::None;
                for _ in 0..step.unsigned_abs() {
                    let a = self.cycle_user(step.signum());
                    if !matches!(a, UiAction::None) {
                        action = a;
                    }
                }
                action
            }
            Some(HitTarget::SessionPill) => self.cycle_session(step),
            Some(HitTarget::DropdownItem(..) | HitTarget::DropdownPanel) => match layout.dropdown {
                Some(ref dd) => self.scroll_dropdown(dd, step),
                None => UiAction::None,
            },
            _ => UiAction::None,
        }
    }

    /// Scroll an open dropdown popup by one item (`step > 0` scrolls towards the end).
    ///
    /// The keyboard highlight is pulled into the new window so that the layout, which always
    /// keeps the highlight visible, does not immediately scroll back.
    pub fn scroll_dropdown(&mut self, dd: &DropdownLayout, step: i32) -> UiAction {
        if !dd.is_scrollable() {
            return UiAction::None;
        }
        let max_first = dd.max_first_visible();
        let current = dd.first_visible.min(max_first);
        let next = current.saturating_add_signed(step as isize).min(max_first);
        if next == current {
            return UiAction::None;
        }
        self.dropdown_scroll = next;
        // Clamp the highlight into the *destination* window: with variable row heights the new
        // window can hold a different number of rows than the current one, and clamping against
        // the stale count makes the layout scroll straight back (scrolling up gets stuck).
        let last = next + dd.visible_count_at(next).saturating_sub(1);
        self.dropdown_highlight = self.dropdown_highlight.clamp(next, last);
        if matches!(
            self.hover,
            Some(crate::ui::state::HoverTarget::DropdownItem(..))
        ) {
            self.hover = None;
        }
        UiAction::Redraw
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

/// Number of consecutive items starting at `start` that fit into `avail_h` (at least one, so a
/// viewport too short for a single row still shows the highlighted entry).
fn visible_count_from(row_heights: &[f64], start: usize, avail_h: f64, gap: f64) -> usize {
    let mut used = 0.0;
    let mut n = 0usize;
    for &h in &row_heights[start..] {
        let next = if n == 0 { h } else { used + gap + h };
        if n > 0 && next > avail_h {
            break;
        }
        used = next;
        n += 1;
    }
    n.max(1)
}

#[allow(clippy::too_many_arguments)]
fn layout_dropdown(
    kind: DropdownKind,
    anchor: Rectangle<f64, Logical>,
    style: &SelectorStyle,
    labels: &[String],
    measured: &[Option<Size<f64, Logical>>],
    viewport: Size<f64, Logical>,
    scroll: usize,
    highlight: usize,
) -> Option<DropdownLayout> {
    if labels.is_empty() {
        return None;
    }
    let mut outer_pad = (style.padding * 0.5).clamp(4.0, 12.0);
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
            Size::from((
                ts.w + 2.0 * item_hpad,
                (ts.h + 2.0 * item_vpad).max(MIN_ROW_H),
            ))
        })
        .collect();

    let content_w = item_sizes
        .iter()
        .map(|s| s.w)
        .fold(anchor.size.w - 2.0 * outer_pad, f64::max);
    let panel_w = (content_w + 2.0 * outer_pad).min((viewport.w - 2.0 * EDGE_MARGIN).max(112.0));
    let item_w = (panel_w - 2.0 * outer_pad).max(1.0);

    // Clamp the popup to the viewport and scroll instead of emitting rows the pointer can never
    // reach. The window always contains the keyboard highlight.
    let count = item_sizes.len();

    // On viewports too short for the edge margins (or even for a single row plus padding) drop
    // the margins and shrink padding and rows, so the panel and every row it draws still live
    // inside `[0, viewport.h]` instead of hanging off the bottom.
    let viewport_h = viewport.h.max(0.0);
    let vmargin = if viewport_h >= 2.0 * EDGE_MARGIN + MIN_ROW_H {
        EDGE_MARGIN
    } else {
        0.0
    };
    let max_panel_h = (viewport_h - 2.0 * vmargin).max(0.0);
    outer_pad = outer_pad.min(max_panel_h / 4.0);
    let avail_h = (max_panel_h - 2.0 * outer_pad).max(0.0);

    let mut row_heights: Vec<f64> = item_sizes.iter().map(|s| s.h).collect();
    // A row taller than the whole content area is squeezed to fit; `visible_count_from` always
    // keeps at least one row, and that row must not overflow the panel.
    for h in &mut row_heights {
        *h = h.min(avail_h);
    }

    let fit_from = |start: usize| visible_count_from(&row_heights, start, avail_h, item_gap);
    let max_first = (0..count).find(|&s| fit_from(s) >= count - s).unwrap_or(0);
    let highlight = highlight.min(count - 1);
    let mut first = scroll.min(max_first).min(highlight);
    while first < highlight && highlight >= first + fit_from(first) {
        first += 1;
    }
    let first = first.min(max_first);
    let visible = &row_heights[first..first + fit_from(first)];

    let panel_h = (2.0 * outer_pad
        + visible.iter().sum::<f64>()
        + item_gap * (visible.len().saturating_sub(1) as f64))
        .min(max_panel_h.max(0.0));

    // Center horizontally on the anchor pill, clamped to viewport margins.
    let ideal_x = anchor.loc.x + (anchor.size.w - panel_w) / 2.0;
    let max_x = (viewport.w - EDGE_MARGIN - panel_w).max(EDGE_MARGIN);
    let panel_x = ideal_x.clamp(EDGE_MARGIN, max_x);

    // Open downward if there is room; otherwise flip upward above the anchor pill.
    let below_y = anchor.loc.y + anchor.size.h + style.menu_gap;
    let above_y = anchor.loc.y - style.menu_gap - panel_h;
    // Both edges are clamped: flipping up must not push the panel past the bottom either.
    let min_y = vmargin;
    let max_y = (viewport_h - vmargin - panel_h).max(min_y);
    let panel_y = if below_y + panel_h <= viewport_h - vmargin || above_y < min_y {
        below_y.clamp(min_y, max_y)
    } else {
        above_y.clamp(min_y, max_y)
    };

    let panel = Rectangle::new(
        Point::from((panel_x, panel_y)),
        Size::from((panel_w, panel_h)),
    );
    let mut y = panel_y + outer_pad;
    let mut items = Vec::with_capacity(visible.len());
    for &h in visible {
        items.push(Rectangle::new(
            Point::from((panel_x + outer_pad, y)),
            Size::from((item_w, h)),
        ));
        y += h + item_gap;
    }

    Some(DropdownLayout {
        kind,
        panel,
        first_visible: first,
        total_items: count,
        items,
        row_heights,
        row_gap: item_gap,
        content_h: avail_h,
    })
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

    use xkbcommon::xkb::Keysym;

    use super::*;
    use crate::power::PowerAction;
    use crate::sessions::Session;
    use crate::state_file::PersistedState;
    use crate::ui::state::{FocusTarget, InputMode, KeyModifiers};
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

    fn many_sessions_state(count: usize) -> (Config, GreeterState) {
        let cfg = Config::default();
        let sessions: Vec<Session> = (0..count)
            .map(|i| Session {
                id: format!("session-{i}.desktop"),
                name: format!("Session {i:02}"),
                cmd: vec![format!("session-{i}")],
                env: vec![],
                desktop_names: vec![],
            })
            .collect();
        let st = GreeterState::new(
            &cfg,
            &PersistedState::default(),
            vec![UserEntry {
                username: "alice".into(),
                display_name: "Alice".into(),
                uid: 1000,
                home: PathBuf::from("/home/alice"),
                shell: PathBuf::from("/bin/bash"),
            }],
            sessions,
            vec![],
            None,
        );
        (cfg, st)
    }

    fn assert_panel_inside_viewport(dd: &DropdownLayout, viewport: Size<f64, Logical>) {
        assert!(
            dd.panel.loc.y >= EDGE_MARGIN - 1e-9,
            "panel top {} above margin",
            dd.panel.loc.y
        );
        assert!(
            dd.panel.loc.y + dd.panel.size.h <= viewport.h - EDGE_MARGIN + 1e-9,
            "panel bottom {} past viewport {}",
            dd.panel.loc.y + dd.panel.size.h,
            viewport.h
        );
        for (idx, r) in dd.visible_items() {
            assert!(
                r.loc.y >= dd.panel.loc.y - 1e-9
                    && r.loc.y + r.size.h <= dd.panel.loc.y + dd.panel.size.h + 1e-9,
                "item {idx} escapes the panel"
            );
        }
    }

    #[test]
    fn tall_dropdown_is_clamped_and_every_item_reachable_by_scrolling() {
        let (cfg, mut st) = many_sessions_state(25);
        let viewport = Size::<f64, Logical>::from((1280.0, 720.0));
        st.toggle_dropdown(DropdownKind::Session);

        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let dd = layout.dropdown.clone().expect("session dropdown open");
        assert_eq!(dd.total_items, 25);
        assert!(
            dd.is_scrollable(),
            "25 items must not fit in 720 logical px"
        );
        assert!(!dd.items.is_empty());
        assert_panel_inside_viewport(&dd, viewport);

        // Every visible rectangle hit-tests to its index in the *full* item list.
        for (idx, r) in dd.visible_items() {
            assert_eq!(
                layout.hit_test(center(r)),
                Some(HitTarget::DropdownItem(DropdownKind::Session, idx))
            );
        }

        // Wheel-scrolling down walks the window to the end of the list without ever drawing
        // outside the viewport, and reaches every item.
        let mut seen: Vec<bool> = vec![false; 25];
        let mut layout = layout;
        for _ in 0..64 {
            let dd = layout.dropdown.clone().expect("dropdown stays open");
            assert_panel_inside_viewport(&dd, viewport);
            for (idx, r) in dd.visible_items() {
                assert_eq!(
                    layout.hit_test(center(r)),
                    Some(HitTarget::DropdownItem(DropdownKind::Session, idx))
                );
                seen[idx] = true;
            }
            let panel_pt = center(dd.panel);
            if matches!(st.on_pointer_scroll(&layout, panel_pt, 1.0), UiAction::None) {
                break;
            }
            layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        }
        assert!(seen.iter().all(|&s| s), "some items were never reachable");

        // At the bottom the last item is visible; scrolling further is a no-op.
        let dd = layout.dropdown.clone().unwrap();
        assert_eq!(dd.first_visible + dd.items.len(), 25);
        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), 1.0),
            UiAction::None
        ));

        // Clicking a scrolled-into-view item selects that very session.
        let (idx, rect) = dd.visible_items().last().unwrap();
        st.on_pointer_click(&layout, center(rect), Instant::now());
        assert_eq!(st.open_dropdown, None);
        assert_eq!(st.selected_session, Some(idx));
        assert_eq!(st.session_pill_label(), Some("Session 24"));
    }

    #[test]
    fn keyboard_navigation_scrolls_tall_dropdown_to_follow_highlight() {
        let (cfg, mut st) = many_sessions_state(30);
        let viewport = Size::<f64, Logical>::from((1280.0, 720.0));
        let now = Instant::now();
        let mods = KeyModifiers::default();
        st.toggle_dropdown(DropdownKind::Session);

        // Opening starts at the top with the highlight visible.
        let dd = ControlsLayout::compute(viewport, &cfg, &st, None)
            .dropdown
            .expect("dropdown open");
        assert_eq!(dd.first_visible, 0);
        assert!(dd.is_scrollable());

        // Walking down the whole list advances the highlight by exactly one row per `Down`
        // and keeps it inside the visible window.
        for step in 0..30 {
            assert_eq!(
                st.dropdown_highlight, step,
                "Down #{step} did not advance the highlight"
            );
            let dd = ControlsLayout::compute(viewport, &cfg, &st, None)
                .dropdown
                .expect("dropdown open");
            assert_panel_inside_viewport(&dd, viewport);
            let visible = dd.first_visible..dd.first_visible + dd.items.len();
            assert!(
                visible.contains(&st.dropdown_highlight),
                "step {step}: highlight {} outside visible {visible:?}",
                st.dropdown_highlight
            );
            st.on_key(Keysym::Down, None, mods, now);
        }

        // Down on the last item wraps to the top and scrolls back up.
        assert_eq!(st.dropdown_highlight, 0);
        let dd = ControlsLayout::compute(viewport, &cfg, &st, None)
            .dropdown
            .expect("dropdown open");
        assert_eq!(dd.first_visible, 0);

        // Up from the first item wraps to the last and scrolls to the end of the list.
        st.on_key(Keysym::Up, None, mods, now);
        assert_eq!(st.dropdown_highlight, 29);
        let dd = ControlsLayout::compute(viewport, &cfg, &st, None)
            .dropdown
            .expect("dropdown open");
        assert_panel_inside_viewport(&dd, viewport);
        assert_eq!(dd.first_visible + dd.items.len(), 30);
        assert!(dd.visible_items().any(|(i, _)| i == 29));
    }

    #[test]
    fn wheel_scroll_pulls_highlight_into_the_new_window() {
        let (cfg, mut st) = many_sessions_state(25);
        let viewport = Size::<f64, Logical>::from((1280.0, 720.0));
        st.toggle_dropdown(DropdownKind::Session);
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let dd = layout.dropdown.clone().unwrap();
        assert_eq!(st.dropdown_highlight, 0);

        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), 1.0),
            UiAction::Redraw
        ));
        assert_eq!(st.dropdown_scroll, 1);
        // The highlight followed the window instead of dragging it back to the top.
        assert_eq!(st.dropdown_highlight, 1);
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let dd = layout.dropdown.clone().unwrap();
        assert_eq!(dd.first_visible, 1);

        // Scrolling back up returns to the top, after which the wheel is a no-op.
        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), -1.0),
            UiAction::Redraw
        ));
        assert_eq!(st.dropdown_scroll, 0);
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let dd = layout.dropdown.clone().unwrap();
        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), -1.0),
            UiAction::None
        ));
    }

    #[test]
    fn short_dropdown_shows_every_item_and_ignores_wheel() {
        let (cfg, mut st) = sample_state_and_config();
        let viewport = Size::<f64, Logical>::from((1280.0, 720.0));
        st.toggle_dropdown(DropdownKind::Session);
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let dd = layout.dropdown.clone().unwrap();

        assert_eq!(dd.first_visible, 0);
        assert_eq!(dd.items.len(), dd.total_items);
        assert!(!dd.is_scrollable());
        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), 1.0),
            UiAction::None
        ));
        assert_eq!(st.dropdown_scroll, 0);
    }

    #[test]
    fn tall_dropdown_fits_tiny_viewports() {
        let (cfg, mut st) = many_sessions_state(40);
        st.toggle_dropdown(DropdownKind::Session);
        for h in [40.0_f64, 48.0, 60.0, 80.0, 120.0, 200.0, 400.0, 1440.0] {
            let viewport = Size::<f64, Logical>::from((800.0, h));
            let dd = ControlsLayout::compute(viewport, &cfg, &st, None)
                .dropdown
                .expect("dropdown open");
            assert!(!dd.items.is_empty(), "h={h}: no item visible");
            assert!(
                dd.panel.size.h <= viewport.h + 1e-9,
                "h={h}: panel {} exceeds viewport",
                dd.panel.size.h
            );
            assert!(
                dd.panel.loc.y >= -1e-9,
                "h={h}: panel top {}",
                dd.panel.loc.y
            );
            assert!(
                dd.panel.loc.y + dd.panel.size.h <= viewport.h + 1e-9,
                "h={h}: panel bottom {} past viewport",
                dd.panel.loc.y + dd.panel.size.h
            );
            for (idx, r) in dd.visible_items() {
                assert!(
                    r.loc.y >= dd.panel.loc.y - 1e-9
                        && r.loc.y + r.size.h <= dd.panel.loc.y + dd.panel.size.h + 1e-9,
                    "h={h}: item {idx} escapes the panel"
                );
                assert!(
                    r.loc.y >= -1e-9 && r.loc.y + r.size.h <= viewport.h + 1e-9,
                    "h={h}: item {idx} escapes the viewport"
                );
            }
        }
    }

    /// Build `MeasuredSizes` whose dropdown rows lay out at exactly `heights` logical px.
    fn measured_rows(cfg: &Config, heights: &[f64]) -> MeasuredSizes {
        let item_vpad = (cfg.session_selector.padding * 0.55).max(5.0);
        MeasuredSizes {
            dropdown_items: heights
                .iter()
                .map(|h| Some(Size::<f64, Logical>::from((120.0, h - 2.0 * item_vpad))))
                .collect(),
            ..MeasuredSizes::default()
        }
    }

    #[test]
    fn scrolling_up_with_variable_row_heights_is_not_stuck() {
        let heights = [70.0_f64, 32.0, 32.0, 32.0];
        let (cfg, mut st) = many_sessions_state(heights.len());
        let measured = measured_rows(&cfg, &heights);
        // Content area of exactly 110px: rows {0,1} fit from the top, rows {1,2,3} from index 1.
        let outer_pad = (cfg.session_selector.padding * 0.5).clamp(4.0, 12.0);
        let viewport =
            Size::<f64, Logical>::from((800.0, 110.0 + 2.0 * EDGE_MARGIN + 2.0 * outer_pad));
        st.toggle_dropdown(DropdownKind::Session);

        let compute = |st: &GreeterState| {
            ControlsLayout::compute_with_sizes(viewport, &cfg, st, None, &measured)
        };
        let dd = compute(&st).dropdown.expect("dropdown open");
        assert_eq!(dd.first_visible, 0);
        assert_eq!(dd.items.len(), 2, "tall first row leaves room for two rows");

        // Scroll down to the last page, then highlight the final row.
        let layout = compute(&st);
        let dd = layout.dropdown.clone().unwrap();
        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), 1.0),
            UiAction::Redraw
        ));
        st.dropdown_highlight = 3;
        let layout = compute(&st);
        let dd = layout.dropdown.clone().unwrap();
        assert_eq!(dd.first_visible, 1);
        assert_eq!(dd.items.len(), 3);

        // Scrolling back up must actually land on (and stay at) the top window {0,1}: the
        // highlight has to be clamped against the destination window, not the current one.
        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), -1.0),
            UiAction::Redraw
        ));
        assert_eq!(st.dropdown_scroll, 0);
        assert_eq!(
            st.dropdown_highlight, 1,
            "highlight must fit window {{0,1}}"
        );
        let dd = compute(&st).dropdown.expect("dropdown open");
        assert_eq!(dd.first_visible, 0, "the list bounced back down");
        assert_eq!(dd.items.len(), 2);
        assert!(dd.visible_items().any(|(i, _)| i == 0));
    }

    #[test]
    fn multi_detent_wheel_scrolls_by_its_full_delta() {
        let (cfg, mut st) = many_sessions_state(25);
        let viewport = Size::<f64, Logical>::from((1280.0, 720.0));
        st.toggle_dropdown(DropdownKind::Session);
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let dd = layout.dropdown.clone().unwrap();
        assert!(dd.is_scrollable());

        // A single `+3` event advances three rows, not one.
        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), 3.0),
            UiAction::Redraw
        ));
        assert_eq!(st.dropdown_scroll, 3);
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let dd = layout.dropdown.clone().unwrap();
        assert_eq!(dd.first_visible, 3);

        // And `-3` walks all the way back to the top.
        assert!(matches!(
            st.on_pointer_scroll(&layout, center(dd.panel), -3.0),
            UiAction::Redraw
        ));
        assert_eq!(st.dropdown_scroll, 0);

        // Over a pill, a multi-detent event cycles by the same amount.
        st.toggle_dropdown(DropdownKind::Session);
        let layout = ControlsLayout::compute(viewport, &cfg, &st, None);
        let session_pt = center(layout.session_pill.unwrap());
        st.on_pointer_scroll(&layout, session_pt, 3.0);
        assert_eq!(st.selected_session, Some(3));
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
