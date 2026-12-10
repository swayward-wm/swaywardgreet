//! GLES rendering of greeter controls (user pill, session pill, power bar, error/status banners)
//! into `Vec<swayward_ui::render::LockElement>` for `WidgetCanvas`'s `extra_elements` hook.

use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::utils::{Logical, Point, Rectangle, Size};
use swayward_ui::config::{Border, Color, CornerRadius, Gradient, Shadow, TextAlign};
use swayward_ui::render::shape::{self, RoundedBox};
use swayward_ui::render::texture::{TextureBuffer, TextureRenderElement};
use swayward_ui::render::{cairo_to_memory, text, upload_memory, LockElement};

use crate::config::{Config, SelectorStyle};
use crate::ui::layout::{
    selector_chevron_font, selector_chevron_slot, ControlsLayout, MeasuredSizes,
};
use crate::ui::state::{
    power_kind_from_action, DropdownKind, FocusTarget, GreeterState, HoverTarget,
};

const BANNER_FONT: &str = "Sans 12";
const BANNER_ROUNDING: f32 = 10.0;

fn banner_text_color() -> Color {
    Color::from_rgba8_unpremul(0xcd, 0xd6, 0xf4, 0xff)
}

fn error_banner_bg_color() -> Color {
    Color::from_rgba8_unpremul(0xa6, 0x1e, 0x2e, 0xd8)
}

fn error_banner_border_color() -> Color {
    Color::from_rgba8_unpremul(0xff, 0x6b, 0x6b, 0xe6)
}

fn status_banner_bg_color() -> Color {
    Color::from_rgba8_unpremul(0x18, 0x18, 0x25, 0xcc)
}

fn status_banner_border_color() -> Color {
    Color::from_rgba8_unpremul(0x89, 0xb4, 0xfa, 0x80)
}

fn solid_border(width: f64, color: Color) -> Option<Border> {
    (width > 0.0).then(|| Border {
        width,
        gradient: Gradient::from(color),
    })
}

fn lift(color: Color) -> Color {
    Color {
        r: (color.r + 0.10).min(1.0),
        g: (color.g + 0.10).min(1.0),
        b: (color.b + 0.12).min(1.0),
        a: (color.a + 0.12).min(1.0),
    }
}

fn power_emphasized(state: &GreeterState, idx: usize) -> bool {
    state.is_power_confirm_pending(idx)
        || state.focus == FocusTarget::PowerButton(idx)
        || state.hover == Some(HoverTarget::PowerButton(idx))
}

#[derive(Debug, Clone, PartialEq)]
struct TextKey {
    text: String,
    font: String,
    color: Color,
    align: TextAlign,
    scale_bits: u64,
}

#[derive(Default)]
struct CachedText {
    key: Option<TextKey>,
    tex: Option<TextureBuffer<GlesTexture>>,
}

impl CachedText {
    fn update(
        &mut self,
        renderer: &mut GlesRenderer,
        content: &str,
        font: &str,
        color: Color,
        align: TextAlign,
        scale: f64,
    ) -> Option<&TextureBuffer<GlesTexture>> {
        let key = TextKey {
            text: content.to_owned(),
            font: font.to_owned(),
            color,
            align,
            scale_bits: scale.to_bits(),
        };
        if self.key.as_ref() != Some(&key) {
            self.tex = rasterize_text(renderer, content, font, color, align, scale);
            self.key = Some(key);
        }
        self.tex.as_ref()
    }

    fn logical_size(&self) -> Option<Size<f64, Logical>> {
        self.tex.as_ref().map(TextureBuffer::logical_size)
    }

    fn texture(&self) -> Option<TextureBuffer<GlesTexture>> {
        self.tex.clone()
    }

    fn clear(&mut self) {
        self.key = None;
        self.tex = None;
    }
}

struct CachedControl {
    box_el: RoundedBox,
    text: CachedText,
    extra: CachedText,
}

impl Default for CachedControl {
    fn default() -> Self {
        Self {
            box_el: RoundedBox::new(),
            text: CachedText::default(),
            extra: CachedText::default(),
        }
    }
}

/// Stateful GLES renderer for the greeter's interactive controls.
///
/// Caches Pango-rasterized text textures and `RoundedBox` shader elements across frames so
/// nothing is re-rasterized unless text, styling, or output scale changes.
#[derive(Default)]
pub struct ControlsRenderer {
    user_pill: CachedControl,
    session_pill: CachedControl,
    dropdown_panel: RoundedBox,
    dropdown_items: Vec<CachedControl>,
    power_buttons: Vec<CachedControl>,
    error_banner: CachedControl,
    status_banner: CachedControl,
}

impl ControlsRenderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Update cached textures, compute the exact logical [`ControlsLayout`] using Pango-measured
    /// text sizes, and emit all control elements in back-to-front order for
    /// `swayward_ui::canvas::Frame::extra_elements`.
    pub fn render(
        &mut self,
        renderer: &mut GlesRenderer,
        viewport_logical: Size<f64, Logical>,
        scale: f64,
        config: &Config,
        state: &GreeterState,
        input_field_rect: Option<Rectangle<f64, Logical>>,
    ) -> (ControlsLayout, Vec<LockElement>) {
        let measured = self.prepare_text_caches(renderer, scale, config, state);
        let layout = ControlsLayout::compute_with_sizes(
            viewport_logical,
            config,
            state,
            input_field_rect,
            &measured,
        );
        let elements = self.emit_elements(renderer, scale, config, state, &layout);
        (layout, elements)
    }

    fn prepare_text_caches(
        &mut self,
        renderer: &mut GlesRenderer,
        scale: f64,
        config: &Config,
        state: &GreeterState,
    ) -> MeasuredSizes {
        let user_text = if state.show_user_pill() {
            let label = state.user_pill_display();
            let show_chevron = state.user_pill_has_dropdown() && !state.user_pill_is_editing();
            let open = state.open_dropdown == Some(DropdownKind::User);
            let mut text_color = config.user_selector.color;
            if state.user_pill_is_placeholder() {
                text_color.a *= 0.55;
            }
            prepare_selector_text(
                renderer,
                &mut self.user_pill,
                &label,
                text_color,
                &config.user_selector,
                show_chevron,
                open,
                scale,
            )
        } else {
            self.user_pill.text.clear();
            self.user_pill.extra.clear();
            None
        };

        let session_text = if let Some(label) = state.session_pill_label() {
            let open = state.open_dropdown == Some(DropdownKind::Session);
            prepare_selector_text(
                renderer,
                &mut self.session_pill,
                label,
                config.session_selector.color,
                &config.session_selector,
                true,
                open,
                scale,
            )
        } else {
            self.session_pill.text.clear();
            self.session_pill.extra.clear();
            None
        };

        let mut dropdown_items = Vec::new();
        if let Some(kind) = state.open_dropdown {
            let style = match kind {
                DropdownKind::User => &config.user_selector,
                DropdownKind::Session => &config.session_selector,
            };
            let labels = state.dropdown_items(kind);
            self.dropdown_items
                .resize_with(labels.len(), CachedControl::default);
            for (i, label) in labels.iter().enumerate() {
                let highlighted = state.dropdown_highlight == i
                    || state.hover == Some(HoverTarget::DropdownItem(kind, i));
                let fg = if highlighted {
                    style.effective_menu_highlight_color()
                } else {
                    style.color
                };
                self.dropdown_items[i].text.update(
                    renderer,
                    label,
                    &style.font,
                    fg,
                    style.menu_align,
                    scale,
                );
                dropdown_items.push(self.dropdown_items[i].text.logical_size());
            }
        } else {
            for item in &mut self.dropdown_items {
                item.text.clear();
            }
        }

        let p = &config.power;
        self.power_buttons
            .resize_with(state.power_actions.len(), CachedControl::default);
        let mut power_texts = Vec::with_capacity(state.power_actions.len());
        let mut power_confirm_texts = Vec::with_capacity(state.power_actions.len());
        for (i, ctrl) in self.power_buttons.iter_mut().enumerate() {
            let kind = power_kind_from_action(state.power_actions[i]);
            let emphasized = power_emphasized(state, i);
            let fg = if emphasized { p.hover_color } else { p.color };
            if state.is_power_confirm_pending(i) {
                ctrl.text.update(
                    renderer,
                    p.confirm_label_for(kind),
                    &p.confirm_font,
                    p.confirm_color,
                    TextAlign::Center,
                    scale,
                );
                ctrl.extra.clear();
                power_confirm_texts.push(ctrl.text.logical_size());
                power_texts.push(None);
            } else {
                let text = p.idle_display_text(kind);
                ctrl.text
                    .update(renderer, &text, &p.font, fg, TextAlign::Center, scale);
                ctrl.extra.clear();
                power_texts.push(ctrl.text.logical_size());
                power_confirm_texts.push(None);
            }
        }

        let error_text = if let Some(msg) = state.effective_error_banner() {
            self.error_banner.text.update(
                renderer,
                msg,
                BANNER_FONT,
                banner_text_color(),
                TextAlign::Center,
                scale,
            );
            self.error_banner.text.logical_size()
        } else {
            self.error_banner.text.clear();
            None
        };

        let status_text = if let Some(msg) = state.status_banner.as_deref() {
            self.status_banner.text.update(
                renderer,
                msg,
                BANNER_FONT,
                banner_text_color(),
                TextAlign::Center,
                scale,
            );
            self.status_banner.text.logical_size()
        } else {
            self.status_banner.text.clear();
            None
        };

        MeasuredSizes {
            user_text,
            session_text,
            dropdown_items,
            power_texts,
            power_confirm_texts,
            error_text,
            status_text,
        }
    }

    fn emit_elements(
        &mut self,
        renderer: &mut GlesRenderer,
        scale: f64,
        config: &Config,
        state: &GreeterState,
        layout: &ControlsLayout,
    ) -> Vec<LockElement> {
        let mut elements = Vec::new();

        if let Some(rect) = layout.user_pill {
            let show_chevron = state.user_pill_has_dropdown() && !state.user_pill_is_editing();
            let active = state.focus == FocusTarget::UserPill
                || state.open_dropdown == Some(DropdownKind::User)
                || state.user_pill_is_editing();
            emit_selector(
                renderer,
                &mut self.user_pill,
                rect,
                &config.user_selector,
                active,
                state.hover == Some(HoverTarget::UserPill),
                show_chevron,
                scale,
                &mut elements,
            );
        }

        if let Some(rect) = layout.session_pill {
            let active = state.focus == FocusTarget::SessionPill
                || state.open_dropdown == Some(DropdownKind::Session);
            emit_selector(
                renderer,
                &mut self.session_pill,
                rect,
                &config.session_selector,
                active,
                state.hover == Some(HoverTarget::SessionPill),
                true,
                scale,
                &mut elements,
            );
        }

        let p = &config.power;
        for (i, &rect) in layout.power_buttons.iter().enumerate() {
            let Some(ctrl) = self.power_buttons.get_mut(i) else {
                break;
            };
            let Some(&action) = state.power_actions.get(i) else {
                break;
            };
            let kind = power_kind_from_action(action);
            let armed = state.is_power_confirm_pending(i);
            let focused = state.focus == FocusTarget::PowerButton(i);
            let emphasized = power_emphasized(state, i);
            let accent = p.accent_for(kind);
            let fill = if armed {
                p.confirm_background
            } else if emphasized {
                accent
            } else {
                p.background
            };
            let border = if armed {
                solid_border(p.border_size.max(2.0), p.confirm_border_color)
            } else if focused {
                solid_border(p.border_size.max(2.0), p.focus_border_color)
            } else if emphasized {
                solid_border(p.border_size, accent)
            } else {
                solid_border(p.border_size, p.border_color)
            };
            let radius = CornerRadius::from(p.rounding.unwrap_or(rect.size.h / 2.0) as f32);
            if armed {
                draw_box_with_text(
                    renderer,
                    ctrl,
                    rect,
                    fill,
                    border,
                    Some(radius),
                    scale,
                    &mut elements,
                );
            } else {
                draw_power_button(
                    renderer,
                    ctrl,
                    rect,
                    fill,
                    border,
                    radius,
                    scale,
                    &mut elements,
                );
            }
        }

        if let Some(ref dd) = layout.dropdown {
            let style = match dd.kind {
                DropdownKind::User => &config.user_selector,
                DropdownKind::Session => &config.session_selector,
            };
            let panel_radius = CornerRadius::from(style.effective_menu_rounding() as f32);
            draw_shape(
                renderer,
                &mut self.dropdown_panel,
                dd.panel,
                style.effective_menu_background(),
                solid_border(
                    style.border_size.max(1.0),
                    style.effective_menu_border_color(),
                ),
                Some(panel_radius),
                scale,
                pill_shadow(),
                &mut elements,
            );
            let item_radius =
                CornerRadius::from((style.effective_menu_rounding() - 4.0).max(4.0) as f32);
            let item_hpad = (style.padding * 1.25).max(10.0);
            let selected_idx = state.dropdown_selected_index(dd.kind);
            for (i, &rect) in dd.items.iter().enumerate() {
                let Some(ctrl) = self.dropdown_items.get_mut(i) else {
                    break;
                };
                let highlighted = state.dropdown_highlight == i
                    || state.hover == Some(HoverTarget::DropdownItem(dd.kind, i));
                let selected = selected_idx == Some(i);
                let fill = if highlighted {
                    Some(style.menu_highlight)
                } else if selected {
                    let mut subtle = style.menu_highlight;
                    subtle.a *= 0.45;
                    Some(subtle)
                } else {
                    None
                };
                if let Some(fill) = fill {
                    draw_shape(
                        renderer,
                        &mut ctrl.box_el,
                        rect,
                        fill,
                        None,
                        Some(item_radius),
                        scale,
                        Shadow::default(),
                        &mut elements,
                    );
                }
                if let Some(buf) = ctrl.text.texture() {
                    let ts = buf.logical_size();
                    let y = rect.loc.y + (rect.size.h - ts.h.min(rect.size.h)) / 2.0;
                    push_text_aligned(
                        buf,
                        rect,
                        rect.size.w,
                        y,
                        style.menu_align,
                        item_hpad,
                        &mut elements,
                    );
                }
            }
        }

        if let Some(rect) = layout.error_banner {
            draw_box_with_text(
                renderer,
                &mut self.error_banner,
                rect,
                error_banner_bg_color(),
                solid_border(1.5, error_banner_border_color()),
                Some(CornerRadius::from(BANNER_ROUNDING)),
                scale,
                &mut elements,
            );
        }

        if let Some(rect) = layout.status_banner {
            draw_box_with_text(
                renderer,
                &mut self.status_banner,
                rect,
                status_banner_bg_color(),
                solid_border(1.0, status_banner_border_color()),
                Some(CornerRadius::from(BANNER_ROUNDING)),
                scale,
                &mut elements,
            );
        }

        elements
    }
}

#[allow(clippy::field_reassign_with_default)]
fn button_shadow() -> Shadow {
    let mut shadow = Shadow::default();
    shadow.on = true;
    shadow.softness = 8.0;
    shadow.spread = 0.0;
    shadow.color = Color::from_rgba8_unpremul(0x11, 0x11, 0x1b, 0x88);
    shadow
}

#[allow(clippy::field_reassign_with_default)]
fn pill_shadow() -> Shadow {
    let mut shadow = Shadow::default();
    shadow.on = true;
    shadow.softness = 16.0;
    shadow.spread = 2.0;
    shadow.color = Color::from_rgba8_unpremul(0x00, 0x00, 0x00, 0xe6);
    shadow
}

fn push_text(
    buf: TextureBuffer<GlesTexture>,
    rect: Rectangle<f64, Logical>,
    area_w: f64,
    y: f64,
    out: &mut Vec<LockElement>,
) {
    push_text_aligned(buf, rect, area_w, y, TextAlign::Center, 2.0, out);
}

fn push_text_aligned(
    buf: TextureBuffer<GlesTexture>,
    rect: Rectangle<f64, Logical>,
    area_w: f64,
    y: f64,
    align: TextAlign,
    hpad: f64,
    out: &mut Vec<LockElement>,
) {
    let ts = buf.logical_size();
    let max_w = (area_w - 2.0 * hpad).max(1.0);
    let max_h = (rect.size.h - 2.0).max(1.0);
    let draw_w = ts.w.min(max_w);
    let draw_h = ts.h.min(max_h);
    let src = (draw_w < ts.w || draw_h < ts.h).then(|| {
        let src_x = match align {
            TextAlign::Left => 0.0,
            TextAlign::Center => ((ts.w - draw_w) / 2.0).max(0.0),
            TextAlign::Right => (ts.w - draw_w).max(0.0),
        };
        Rectangle::new(Point::from((src_x, 0.0)), Size::from((draw_w, draw_h)))
    });
    let x = match align {
        TextAlign::Left => rect.loc.x + hpad,
        TextAlign::Center => rect.loc.x + (area_w - draw_w) / 2.0,
        TextAlign::Right => rect.loc.x + area_w - hpad - draw_w,
    };
    let loc = Point::<f64, Logical>::from((x, y));
    out.push(LockElement::Texture(
        TextureRenderElement::from_texture_buffer(
            buf,
            loc,
            1.0,
            src,
            src.map(|s| s.size),
            Kind::Unspecified,
        ),
    ));
}

#[allow(clippy::too_many_arguments)]
fn draw_shape(
    renderer: &mut GlesRenderer,
    box_el: &mut RoundedBox,
    rect: Rectangle<f64, Logical>,
    fill: Color,
    border: Option<Border>,
    radius: Option<CornerRadius>,
    scale: f64,
    shadow: Shadow,
    out: &mut Vec<LockElement>,
) {
    let mut push = |e: shape::Element| out.push(e.into());
    box_el.render(
        renderer,
        shape::Params {
            size: rect.size,
            fill: Some(fill),
            border,
            radius,
            shadow,
            scale,
            alpha: 1.0,
        },
        rect.loc,
        &mut push,
    );
}

#[allow(clippy::too_many_arguments)]
fn prepare_selector_text(
    renderer: &mut GlesRenderer,
    ctrl: &mut CachedControl,
    label: &str,
    text_color: Color,
    style: &SelectorStyle,
    show_chevron: bool,
    open: bool,
    scale: f64,
) -> Option<Size<f64, Logical>> {
    ctrl.text.update(
        renderer,
        label,
        &style.font,
        text_color,
        TextAlign::Center,
        scale,
    );
    let chevron_glyph = if show_chevron {
        style.effective_chevron(open)
    } else {
        ""
    };
    if chevron_glyph.is_empty() {
        ctrl.extra.clear();
    } else {
        let chevron_font = selector_chevron_font(style);
        ctrl.extra.update(
            renderer,
            chevron_glyph,
            &chevron_font,
            style.effective_chevron_color(),
            TextAlign::Center,
            scale,
        );
    }
    ctrl.text.logical_size()
}

#[allow(clippy::too_many_arguments)]
fn emit_selector(
    renderer: &mut GlesRenderer,
    ctrl: &mut CachedControl,
    rect: Rectangle<f64, Logical>,
    style: &SelectorStyle,
    focused: bool,
    hovered: bool,
    show_chevron: bool,
    scale: f64,
    out: &mut Vec<LockElement>,
) {
    let border = if focused {
        solid_border(style.border_size.max(2.0), style.focus_border_color)
    } else if hovered {
        solid_border(style.border_size, style.hover_border_color)
    } else {
        solid_border(style.border_size, style.border_color)
    };
    let fill = if hovered && !focused {
        lift(style.background)
    } else {
        style.background
    };
    draw_shape(
        renderer,
        &mut ctrl.box_el,
        rect,
        fill,
        border,
        Some(CornerRadius::from(style.rounding as f32)),
        scale,
        pill_shadow(),
        out,
    );

    let chevron_slot = if show_chevron {
        selector_chevron_slot(style)
    } else {
        0.0
    };
    let text_area = (rect.size.w - chevron_slot).max(1.0);
    if let Some(buf) = ctrl.text.texture() {
        let ts = buf.logical_size();
        let y = rect.loc.y + (rect.size.h - ts.h.min(rect.size.h)) / 2.0;
        push_text(buf, rect, text_area, y, out);
    }
    if chevron_slot > 0.0 {
        if let Some(buf) = ctrl.extra.texture() {
            let ts = buf.logical_size();
            let draw_w = ts.w.min(chevron_slot);
            let draw_h = ts.h.min(rect.size.h);
            let loc = Point::<f64, Logical>::from((
                rect.loc.x + rect.size.w - chevron_slot + (chevron_slot - draw_w) / 2.0 - 4.0,
                rect.loc.y + (rect.size.h - draw_h) / 2.0,
            ));
            out.push(LockElement::Texture(
                TextureRenderElement::from_texture_buffer(
                    buf,
                    loc,
                    1.0,
                    None,
                    None,
                    Kind::Unspecified,
                ),
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_power_button(
    renderer: &mut GlesRenderer,
    ctrl: &mut CachedControl,
    rect: Rectangle<f64, Logical>,
    fill: Color,
    border: Option<Border>,
    radius: CornerRadius,
    scale: f64,
    out: &mut Vec<LockElement>,
) {
    draw_shape(
        renderer,
        &mut ctrl.box_el,
        rect,
        fill,
        border,
        Some(radius),
        scale,
        button_shadow(),
        out,
    );
    if let Some(buf) = ctrl.text.texture() {
        let ts = buf.logical_size();
        let draw_w = ts.w.min(rect.size.w);
        let draw_h = ts.h.min(rect.size.h);
        let src = (draw_w < ts.w || draw_h < ts.h).then(|| {
            Rectangle::new(
                Point::from((
                    ((ts.w - draw_w) / 2.0).max(0.0),
                    ((ts.h - draw_h) / 2.0).max(0.0),
                )),
                Size::from((draw_w, draw_h)),
            )
        });
        let loc = Point::<f64, Logical>::from((
            rect.loc.x + (rect.size.w - draw_w) / 2.0,
            rect.loc.y + (rect.size.h - draw_h) / 2.0,
        ));
        out.push(LockElement::Texture(
            TextureRenderElement::from_texture_buffer(
                buf,
                loc,
                1.0,
                src,
                src.map(|s| s.size),
                Kind::Unspecified,
            ),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_box_with_text(
    renderer: &mut GlesRenderer,
    ctrl: &mut CachedControl,
    rect: Rectangle<f64, Logical>,
    fill: Color,
    border: Option<Border>,
    radius: Option<CornerRadius>,
    scale: f64,
    out: &mut Vec<LockElement>,
) {
    let mut push = |e: shape::Element| out.push(e.into());
    ctrl.box_el.render(
        renderer,
        shape::Params {
            size: rect.size,
            fill: Some(fill),
            border,
            radius,
            shadow: Shadow::default(),
            scale,
            alpha: 1.0,
        },
        rect.loc,
        &mut push,
    );

    if let Some(buf) = ctrl.text.texture() {
        let ts = buf.logical_size();
        let max_w = (rect.size.w - 8.0).max(1.0);
        let max_h = (rect.size.h - 4.0).max(1.0);
        let draw_w = ts.w.min(max_w);
        let draw_h = ts.h.min(max_h);
        let src = (draw_w < ts.w || draw_h < ts.h).then(|| {
            Rectangle::new(
                Point::from((((ts.w - draw_w) / 2.0).max(0.0), 0.0)),
                Size::from((draw_w, draw_h)),
            )
        });
        let loc = Point::<f64, Logical>::from((
            rect.loc.x + (rect.size.w - draw_w) / 2.0,
            rect.loc.y + (rect.size.h - draw_h) / 2.0,
        ));
        out.push(LockElement::Texture(
            TextureRenderElement::from_texture_buffer(
                buf,
                loc,
                1.0,
                src,
                src.map(|s| s.size),
                Kind::Unspecified,
            ),
        ));
    }
}

fn rasterize_text(
    renderer: &mut GlesRenderer,
    content: &str,
    font: &str,
    color: Color,
    align: TextAlign,
    scale: f64,
) -> Option<TextureBuffer<GlesTexture>> {
    match text::render(content, font, color, align, false, scale) {
        Ok(Some(surface)) => {
            match cairo_to_memory(surface, scale).and_then(|mem| upload_memory(renderer, &mem)) {
                Ok(tex) => Some(tex),
                Err(err) => {
                    tracing::warn!("greeter control text upload failed: {err:#}");
                    None
                }
            }
        }
        Ok(None) => None,
        Err(err) => {
            tracing::warn!("greeter control text render failed: {err:#}");
            None
        }
    }
}
