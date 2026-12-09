//! GLES rendering of greeter controls (user pill, session pill, power bar, error/status banners)
//! into `Vec<swayward_ui::render::LockElement>` for `WidgetCanvas`'s `extra_elements` hook.

use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::utils::{Logical, Point, Rectangle, Size};
use swayward_ui::config::{Border, Color, CornerRadius, Gradient, Shadow, TextAlign};
use swayward_ui::render::shape::{self, RoundedBox};
use swayward_ui::render::texture::{TextureBuffer, TextureRenderElement};
use swayward_ui::render::{cairo_to_memory, text, upload_memory, LockElement};

use crate::config::Config;
use crate::ui::layout::{ControlsLayout, MeasuredSizes};
use crate::ui::state::{FocusTarget, GreeterState};

const POWER_FONT: &str = "Sans 12";
const BANNER_FONT: &str = "Sans 12";
const POWER_ROUNDING: f32 = 10.0;
const BANNER_ROUNDING: f32 = 10.0;

fn focus_border_color() -> Color {
    Color::from_rgba8_unpremul(0x89, 0xb4, 0xfa, 0xff)
}

fn subtle_border_color() -> Color {
    Color::from_rgba8_unpremul(0xff, 0xff, 0xff, 0x38)
}

fn power_bg_color() -> Color {
    Color::from_rgba8_unpremul(0x00, 0x00, 0x00, 0x66)
}

fn power_text_color() -> Color {
    Color::from_rgba8_unpremul(0xff, 0xff, 0xff, 0xf2)
}

fn alert_bg_color() -> Color {
    Color::from_rgba8_unpremul(0xc9, 0x2a, 0x2a, 0xcc)
}

fn alert_border_color() -> Color {
    Color::from_rgba8_unpremul(0xff, 0x87, 0x87, 0xff)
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

fn solid_border(width: f64, color: Color) -> Border {
    Border {
        width,
        gradient: Gradient::from(color),
    }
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
}

impl Default for CachedControl {
    fn default() -> Self {
        Self {
            box_el: RoundedBox::new(),
            text: CachedText::default(),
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

    /// Render controls using a caller-supplied [`ControlsLayout`].
    pub fn render_with_layout(
        &mut self,
        renderer: &mut GlesRenderer,
        scale: f64,
        config: &Config,
        state: &GreeterState,
        layout: &ControlsLayout,
    ) -> Vec<LockElement> {
        let _ = self.prepare_text_caches(renderer, scale, config, state);
        self.emit_elements(renderer, scale, config, state, layout)
    }

    fn prepare_text_caches(
        &mut self,
        renderer: &mut GlesRenderer,
        scale: f64,
        config: &Config,
        state: &GreeterState,
    ) -> MeasuredSizes {
        let user_text = if state.show_user_pill() {
            self.user_pill.text.update(
                renderer,
                state.user_pill_label(),
                &config.user_selector.font,
                config.user_selector.color,
                TextAlign::Center,
                scale,
            );
            self.user_pill.text.logical_size()
        } else {
            self.user_pill.text.clear();
            None
        };

        let session_text = if let Some(label) = state.session_pill_label() {
            self.session_pill.text.update(
                renderer,
                label,
                &config.session_selector.font,
                config.session_selector.color,
                TextAlign::Center,
                scale,
            );
            self.session_pill.text.logical_size()
        } else {
            self.session_pill.text.clear();
            None
        };

        self.power_buttons
            .resize_with(state.power_actions.len(), CachedControl::default);
        let mut power_texts = Vec::with_capacity(state.power_actions.len());
        for (i, ctrl) in self.power_buttons.iter_mut().enumerate() {
            let label = state.power_button_label(i).unwrap_or("");
            ctrl.text.update(
                renderer,
                label,
                POWER_FONT,
                power_text_color(),
                TextAlign::Center,
                scale,
            );
            power_texts.push(ctrl.text.logical_size());
        }

        let error_text = if let Some(msg) = state.error_banner.as_deref() {
            self.error_banner.text.update(
                renderer,
                msg,
                BANNER_FONT,
                power_text_color(),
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
                power_text_color(),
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
            power_texts,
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
            let focused = state.focus == FocusTarget::UserPill;
            let border = if focused {
                solid_border(2.0, focus_border_color())
            } else {
                solid_border(1.0, subtle_border_color())
            };
            draw_box_with_text(
                renderer,
                &mut self.user_pill,
                rect,
                config.user_selector.background,
                Some(border),
                Some(CornerRadius::from(config.user_selector.rounding as f32)),
                scale,
                &mut elements,
            );
        }

        if let Some(rect) = layout.session_pill {
            let focused = state.focus == FocusTarget::SessionPill;
            let border = if focused {
                solid_border(2.0, focus_border_color())
            } else {
                solid_border(1.0, subtle_border_color())
            };
            draw_box_with_text(
                renderer,
                &mut self.session_pill,
                rect,
                config.session_selector.background,
                Some(border),
                Some(CornerRadius::from(config.session_selector.rounding as f32)),
                scale,
                &mut elements,
            );
        }

        for (i, &rect) in layout.power_buttons.iter().enumerate() {
            let Some(ctrl) = self.power_buttons.get_mut(i) else {
                break;
            };
            let armed = state.is_power_confirm_pending(i);
            let focused = state.focus == FocusTarget::PowerButton(i);
            let fill = if armed {
                alert_bg_color()
            } else {
                power_bg_color()
            };
            let border = if armed {
                solid_border(2.0, alert_border_color())
            } else if focused {
                solid_border(2.0, focus_border_color())
            } else {
                solid_border(1.0, subtle_border_color())
            };
            draw_box_with_text(
                renderer,
                ctrl,
                rect,
                fill,
                Some(border),
                Some(CornerRadius::from(POWER_ROUNDING)),
                scale,
                &mut elements,
            );
        }

        if let Some(rect) = layout.error_banner {
            draw_box_with_text(
                renderer,
                &mut self.error_banner,
                rect,
                error_banner_bg_color(),
                Some(solid_border(1.5, error_banner_border_color())),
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
                Some(solid_border(1.0, status_banner_border_color())),
                Some(CornerRadius::from(BANNER_ROUNDING)),
                scale,
                &mut elements,
            );
        }

        elements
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
