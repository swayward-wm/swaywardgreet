//! Wayland surface wrapper (`wlr-layer-shell-v1` or `xdg-shell`) around
//! [`swayward_ui::canvas::WidgetCanvas`] and [`crate::ui::render::ControlsRenderer`], plus
//! multi-monitor active-output tracking.

use smithay::utils::{Physical, Size};
use smithay_client_toolkit::shell::wlr_layer::{KeyboardInteractivity, LayerSurface};
use smithay_client_toolkit::shell::xdg::window::Window;
use smithay_client_toolkit::shell::WaylandSurface as _;
use swayward_ui::animation::Clock;
use swayward_ui::canvas::{Frame, TextResolver, WidgetCanvas};
pub use swayward_ui::canvas::{Images, OutputInfo};
use swayward_ui::egl::Gpu;
use swayward_ui::state::AuthView;
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::Proxy as _;

use crate::config::Config;
use crate::ui::layout::ControlsLayout;
use crate::ui::render::ControlsRenderer;
use crate::ui::state::GreeterState;

/// Surface role for a greeter output or window.
pub enum Role {
    /// Primary mode: one `Overlay` layer surface per `wl_output`.
    Layer {
        layer_surface: LayerSurface,
        output: WlOutput,
    },
    /// Fallback (`cage`, non-layer-shell compositor) or `--preview` mode.
    Xdg { window: Window, info: OutputInfo },
}

/// One greeter surface (layer surface on a physical output, or an `xdg-shell` toplevel window).
pub struct Surface {
    // Fields drop in declaration order: the EGL surface inside `canvas` (and its `wl_egl_window`),
    // GLES textures in `controls`, and `fractional` (`wp_fractional_scale` + `wp_viewport`) MUST
    // drop before `wl_surface`, which is destroyed with `role`.
    pub canvas: WidgetCanvas,
    pub controls: ControlsRenderer,
    pub fractional: Option<crate::scale::PerSurface>,
    pub role: Role,
    /// Latest logical-coordinate hit-test layout for interactive controls on this surface.
    pub layout: ControlsLayout,
    /// A `configure` event has arrived; nothing may be attached before then.
    pub configured: bool,
    /// Scale came from the compositor for this surface (`wp_fractional_scale_v1` or
    /// `wl_surface::preferred_buffer_scale`), not just `wl_output.scale`.
    pub scale_known: bool,
    /// Whether this layer surface currently holds `KeyboardInteractivity::Exclusive`.
    pub keyboard_exclusive: bool,
}

impl Surface {
    pub fn new(role: Role) -> Self {
        Self {
            canvas: WidgetCanvas::new(),
            controls: ControlsRenderer::new(),
            fractional: None,
            role,
            layout: ControlsLayout::default(),
            configured: false,
            scale_known: false,
            keyboard_exclusive: false,
        }
    }

    pub fn wl_surface(&self) -> &WlSurface {
        match &self.role {
            Role::Layer { layer_surface, .. } => layer_surface.wl_surface(),
            Role::Xdg { window, .. } => window.wl_surface(),
        }
    }

    /// Unique Wayland protocol object ID of the underlying `wl_surface`.
    pub fn surface_id(&self) -> u32 {
        self.wl_surface().id().protocol_id()
    }

    pub fn output(&self) -> Option<&WlOutput> {
        match &self.role {
            Role::Layer { output, .. } => Some(output),
            Role::Xdg { .. } => None,
        }
    }

    pub fn buffer_size(&self) -> Size<i32, Physical> {
        self.canvas.buffer_size()
    }

    /// Update `KeyboardInteractivity` on a `wlr-layer-shell-v1` surface and commit if changed.
    /// Returns `true` if interactivity actually changed.
    pub fn set_keyboard_exclusive(&mut self, exclusive: bool) -> bool {
        if self.keyboard_exclusive == exclusive {
            return false;
        }
        self.keyboard_exclusive = exclusive;
        if let Role::Layer { layer_surface, .. } = &self.role {
            let mode = if exclusive {
                KeyboardInteractivity::Exclusive
            } else {
                KeyboardInteractivity::None
            };
            layer_surface.set_keyboard_interactivity(mode);
            layer_surface.wl_surface().commit();
        }
        true
    }

    /// Pick this output's widgets and drop cached widget textures. Called on configure and scale
    /// changes.
    pub fn layout(&mut self, config: &Config, info: &OutputInfo) {
        self.canvas.layout(&config.widgets, info);
    }

    /// Create or resize the EGL surface to match the current logical size and scale, and update
    /// `wp_viewport` or `wl_surface::set_buffer_scale`.
    pub fn ensure_egl(&mut self, gpu: Option<&Gpu>) -> anyhow::Result<()> {
        let wl = self.wl_surface().clone();
        self.canvas.ensure_egl(&wl, gpu)?;
        let size = self.buffer_size();
        match &self.fractional {
            Some(f) => {
                tracing::debug!(
                    "fractional scale: on, {} -> {}x{} buffer for {}x{}",
                    self.canvas.scale,
                    size.w,
                    size.h,
                    self.canvas.size.w,
                    self.canvas.size.h
                );
                f.viewport
                    .set_destination(self.canvas.size.w, self.canvas.size.h);
                wl.set_buffer_scale(1);
            }
            None => {
                let scale = self.canvas.scale.round().max(1.0) as i32;
                tracing::debug!("fractional scale: unavailable, using integer scale {scale}");
                wl.set_buffer_scale(scale);
            }
        }
        Ok(())
    }

    /// Draw a frame if anything changed. Returns `true` if a buffer was swapped.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        gpu: &mut Gpu,
        config: &Config,
        images: &Images,
        state: &GreeterState,
        clock: &Clock,
        opacity: f32,
        time: (u32, u32),
        active: bool,
    ) -> anyhow::Result<bool> {
        if !self.configured {
            return Ok(false);
        }
        let (mut layout, extra_elements) = if active {
            self.controls.render(
                &mut gpu.renderer,
                self.canvas.size.to_f64(),
                self.canvas.scale,
                config,
                state,
                self.canvas.input_field_rect(),
            )
        } else {
            (ControlsLayout::default(), Vec::new())
        };

        let mut auth: AuthView<'_> = state.auth_view();
        if !active {
            auth.focused = false;
        }

        let mut resolver = GreeterTextResolver { state, time };
        let frame = Frame {
            widgets: &config.widgets,
            animations: &config.animations,
            auth,
            clock,
            opacity,
            extra_elements,
            force_fail_background: false,
        };
        let swapped = self.canvas.draw(gpu, frame, images, &mut resolver)?;
        if active {
            layout.input_field = self.canvas.input_field_rect().or(layout.input_field);
            self.layout = layout;
        } else {
            self.layout = ControlsLayout::default();
        }
        Ok(swapped)
    }
}

struct GreeterTextResolver<'a> {
    state: &'a GreeterState,
    time: (u32, u32),
}

impl TextResolver for GreeterTextResolver<'_> {
    fn resolve_label(&mut self, _index: usize, template: &str) -> String {
        if swayward_ui::textvars::Template::is_cmd(template) {
            return String::new();
        }
        self.state.resolve_template(template, self.time)
    }

    fn resolve_template(&mut self, template: &str) -> String {
        self.state.resolve_template(template, self.time)
    }
}

/// Pure multi-monitor active-output tracker.
///
/// Tracks which surface ID currently owns interactive greeter controls and
/// `KeyboardInteractivity::Exclusive`. Pointer `enter` events are deliberately ignored so
/// bumping the mouse mid-password does not teleport focus; only explicit pointer clicks (or
/// removal of the active output) change `active`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ActiveOutputTracker {
    order: Vec<u32>,
    active: Option<u32>,
}

/// Change in active output returned by [`ActiveOutputTracker`] transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveChange {
    pub previous: Option<u32>,
    pub current: Option<u32>,
}

impl ActiveOutputTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Currently active surface ID, if any surface exists.
    #[cfg(test)]
    pub fn active(&self) -> Option<u32> {
        self.active
    }

    pub fn is_active(&self, id: u32) -> bool {
        self.active == Some(id)
    }

    /// Register a new surface. If no surface is active yet, it becomes active.
    pub fn add(&mut self, id: u32) -> Option<ActiveChange> {
        if !self.order.contains(&id) {
            self.order.push(id);
        }
        if self.active.is_none() {
            self.active = Some(id);
            return Some(ActiveChange {
                previous: None,
                current: Some(id),
            });
        }
        None
    }

    /// Handle a pointer `enter` event on `id`: intentionally a no-op so moving the mouse across
    /// monitors never steals keyboard focus.
    pub fn on_pointer_enter(&mut self, _id: u32) -> Option<ActiveChange> {
        None
    }

    /// Handle a pointer button press on `id`: switches active output to `id` if it is a known
    /// non-active surface.
    pub fn on_pointer_click(&mut self, id: u32) -> Option<ActiveChange> {
        if !self.order.contains(&id) || self.active == Some(id) {
            return None;
        }
        let previous = self.active;
        self.active = Some(id);
        Some(ActiveChange {
            previous,
            current: Some(id),
        })
    }

    /// Remove a surface (on `layer_surface::closed` or `wl_output` removal). If it was active,
    /// immediately migrates active status to the first remaining surface.
    pub fn remove(&mut self, id: u32) -> Option<ActiveChange> {
        self.order.retain(|&x| x != id);
        if self.active == Some(id) {
            let next = self.order.first().copied();
            self.active = next;
            return Some(ActiveChange {
                previous: Some(id),
                current: next,
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_output_becomes_active_and_enter_does_not_switch() {
        let mut t = ActiveOutputTracker::new();
        assert_eq!(
            t.add(10),
            Some(ActiveChange {
                previous: None,
                current: Some(10)
            })
        );
        assert_eq!(t.add(20), None);
        assert_eq!(t.active(), Some(10));

        // Pointer entering monitor 20 must NOT steal focus.
        assert_eq!(t.on_pointer_enter(20), None);
        assert_eq!(t.active(), Some(10));
        assert!(t.is_active(10));
        assert!(!t.is_active(20));
    }

    #[test]
    fn click_on_inactive_output_switches_active() {
        let mut t = ActiveOutputTracker::new();
        t.add(10);
        t.add(20);

        // Clicking active output is a no-op for active-output switching.
        assert_eq!(t.on_pointer_click(10), None);
        assert_eq!(t.active(), Some(10));

        // Clicking inactive output switches active from 10 -> 20.
        assert_eq!(
            t.on_pointer_click(20),
            Some(ActiveChange {
                previous: Some(10),
                current: Some(20)
            })
        );
        assert_eq!(t.active(), Some(20));
        assert!(t.is_active(20));
        assert!(!t.is_active(10));

        // Unknown surface id is ignored.
        assert_eq!(t.on_pointer_click(999), None);
        assert_eq!(t.active(), Some(20));
    }

    #[test]
    fn unplugging_active_output_migrates_to_first_remaining() {
        let mut t = ActiveOutputTracker::new();
        t.add(10);
        t.add(20);
        t.add(30);
        t.on_pointer_click(20);
        assert_eq!(t.active(), Some(20));

        // Removing an inactive output does not change active.
        assert_eq!(t.remove(30), None);
        assert_eq!(t.active(), Some(20));

        // Removing the active output migrates to the first remaining output (10).
        assert_eq!(
            t.remove(20),
            Some(ActiveChange {
                previous: Some(20),
                current: Some(10)
            })
        );
        assert_eq!(t.active(), Some(10));

        // Removing the last output leaves None.
        assert_eq!(
            t.remove(10),
            Some(ActiveChange {
                previous: Some(10),
                current: None
            })
        );
        assert_eq!(t.active(), None);

        // Plugging a new output in makes it active again.
        assert_eq!(
            t.add(40),
            Some(ActiveChange {
                previous: None,
                current: Some(40)
            })
        );
        assert_eq!(t.active(), Some(40));
    }
}
