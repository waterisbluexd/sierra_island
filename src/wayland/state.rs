use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use smithay_client_toolkit::reexports::calloop::{LoopHandle, RegistrationToken, channel::Sender};
use smithay_client_toolkit::reexports::client::QueueHandle;

use slint::{
    ComponentHandle, ModelRc, PhysicalSize, SharedPixelBuffer, SharedString,
    platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor},
};

use smithay_client_toolkit::{
    compositor::CompositorState, output::OutputState, registry::RegistryState, seat::SeatState,
    shell::wlr_layer::LayerShell, shm::slot::SlotPool,
};

use crate::wayland::{
    output_surface::OutputSurface, surface::COLLAPSED_HEIGHT, time::update_time_state,
};

use crate::discovery::ApplicationDiscovery;

pub const CLOSE_DELAY: Duration = Duration::from_secs(2);
pub const COLLAPSE_DELAY: Duration = Duration::from_millis(220);
pub const HEIGHT_ANIM_DURATION: Duration = Duration::from_millis(200);
pub const MAX_ISLAND_HEIGHT: u32 = 200;

#[derive(Debug, Clone, Copy)]
pub enum EventCommand {
    PointerEnter,
    PointerLeave,
    ScheduleCollapseTimer,
    Toggle,
}

pub struct SierraState {
    pub registry_state: RegistryState,
    pub compositor_state: CompositorState,
    pub layer_shell: LayerShell,
    pub qh: QueueHandle<SierraState>,
    pub loop_handle: LoopHandle<'static, SierraState>,
    pub surfaces: Vec<OutputSurface>,
    pub seat_state: SeatState,
    pub output_state: OutputState,
    pub shm: smithay_client_toolkit::shm::Shm,
    pub pool: SlotPool,
    pub slint_buffer: Option<SharedPixelBuffer<PremultipliedRgbaColor>>,
    pub slint_window: Rc<MinimalSoftwareWindow>,
    pub island: crate::Island,
    pub pointer: Option<smithay_client_toolkit::reexports::client::protocol::wl_pointer::WlPointer>,
    pub keyboard:
        Option<smithay_client_toolkit::reexports::client::protocol::wl_keyboard::WlKeyboard>,
    pub island_keyboard_entered: bool,
    pub shortcut_modifiers_active: bool,
    pub width: u32,
    pub height: u32,
    pub configured: bool,
    pub trigger_hovered: bool,
    pub island_hovered: bool,
    pub island_expanded: bool,
    pub island_visible: bool,
    pub refresh_rate_mhz: i32,
    pub launch_dismissed: bool,
    pub hover_suppressed: bool,
    pub command_sender: Option<Sender<EventCommand>>,
    pub close_timer_pending: bool,
    pub collapse_timer_pending: bool,
    pub close_timer_token: Option<RegistrationToken>,
    pub collapse_timer_token: Option<RegistrationToken>,
    pub animation_timer_token: Option<RegistrationToken>,
    pub search_results: ModelRc<SharedString>,
    pub search_results_rx: std::sync::mpsc::Receiver<(Vec<SharedString>, Vec<String>)>,
    pub search_results_full: Vec<String>,
    pub wallpaper_rx: std::sync::mpsc::Receiver<crate::widgets::wallpaper::WallpaperSnapshot>,
    pub discovery: Rc<RefCell<ApplicationDiscovery>>,
    pub height_target: u32,
    pub height_anim_from: u32,
    pub height_anim_start: Instant,
    pub height_animating: bool,
    pub prof: crate::wayland::profiling::Stats,
}

impl SierraState {
    pub fn update_time(&self) {
        update_time_state(&self.island);
    }

    pub fn draw(&mut self) -> bool {
        let draw_timer = crate::wayland::profiling::Timer::start();

        if !self.configured {
            return false;
        }

        let search_timer = crate::wayland::profiling::Timer::start();
        let mut results_received = false;
        while let Ok((names, full_names)) = self.search_results_rx.try_recv() {
            results_received = true;
            self.search_results = names.as_slice().into();
            self.search_results_full = full_names;
            self.island.set_search_results(self.search_results.clone());

            // Automatically select the first result whenever results appear,
            // or clear the selection when there are none.
            let search_nav = self.island.global::<crate::SearchNavigation>();
            if !names.is_empty() {
                search_nav.set_selected_index(0);
                search_nav.set_window_start(0);
                if let Some(first) = names.first() {
                    search_nav.set_selected_result(first.clone());
                }
            } else {
                search_nav.set_selected_index(-1);
                search_nav.set_window_start(0);
                search_nav.set_selected_result("".into());
            }
        }
        if results_received {
            self.prof.search_processing.add(search_timer.elapsed_ns());
            self.prof.search_results_received += 1;
        }

        // Apply latest wallpaper snapshot (sent by the worker thread only
        // after a successful gSlapper change, or the initial query).
        let wallpaper_state = self.island.global::<crate::WallpaperState>();
        while let Ok(snapshot) = self.wallpaper_rx.try_recv() {
            wallpaper_state.set_current_name(snapshot.current_name.into());
            wallpaper_state.set_has_prev(snapshot.has_prev);
            wallpaper_state.set_has_next(snapshot.has_next);
        }

        let (new_width, new_height) = self.content_size();
        let new_width = new_width.max(1);
        let new_height = new_height.clamp(1, MAX_ISLAND_HEIGHT);

        // Recalculate the target whenever the search results change so the animation
        // always interpolates toward the latest content height, in either direction.
        // While the island is hidden/collapsing the target is owned by collapse_island.
        if self.island_visible && new_height != self.height_target {
            self.height_target = new_height;
            self.height_anim_from = self.height;
            self.height_anim_start = Instant::now();
            self.height_animating = true;
        }

        let mut height = self.height;
        if self.height_animating {
            let elapsed = Instant::now().duration_since(self.height_anim_start);
            let t = (elapsed.as_secs_f64() / HEIGHT_ANIM_DURATION.as_secs_f64()).clamp(0.0, 1.0);
            // Ease-out cubic: quick at the start, subtle as it settles.
            let eased = 1.0 - (1.0 - t).powi(3);
            let from = self.height_anim_from as f64;
            let target = self.height_target as f64;
            height = (from + (target - from) * eased).round() as u32;
            if t >= 1.0 {
                self.height_animating = false;
                height = self.height_target;
            }
        }

        if new_width != self.width || height != self.height {
            self.resize_island(new_width, height);
        }

        let render_result = self.render_surfaces();
        self.prof.draw_invocations.add(draw_timer.elapsed_ns());
        if render_result {
            if self.prof.rendered_frames == 0 {
                self.prof.record_first_render(draw_timer.elapsed_ns());
            }
        } else {
            self.prof.record_skip();
        }
        self.prof.print_summary(false);

        // Stop animation timer when no animation work is needed. Keep it active
        // if Slint just rendered an animation frame (render_result == true), so
        // declarative Slint animations (e.g. y/opacity on visible-requested
        // changes) can advance frame by frame during the close-delay gap.
        if self.animation_timer_token.is_some() && !self.animation_timer_needed() && !render_result
        {
            self.remove_animation_timer();
        }

        render_result
    }

    pub fn content_size(&self) -> (u32, u32) {
        let width = self.island.get_content_width().ceil() as u32;
        let height = self.island.get_content_height().ceil() as u32;

        (width.max(1), height.max(1))
    }

    pub fn resize_island(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;

        self.slint_window.set_size(PhysicalSize::new(width, height));

        self.slint_buffer = None;

        for surface in self.surfaces.iter_mut().filter(|s| s.active) {
            surface.buffer = None;
        }

        self.sync_surface_sizes();

        self.island.window().request_redraw();
    }

    pub fn show_island(&mut self) {
        self.close_timer_pending = false;
        self.collapse_timer_pending = false;

        if !self.island_visible {
            self.island.set_visible_requested(true);
            self.island.window().request_redraw();
            self.island_visible = true;
        }
        let target = self.content_size().1.clamp(1, MAX_ISLAND_HEIGHT);
        if target != self.height_target {
            self.height_target = target;
            self.height_anim_from = self.height;
            self.height_anim_start = Instant::now();
            self.height_animating = true;
        }
        self.island_expanded = true;

        self.apply_keyboard_interactivity();
        self.ensure_animation_timer();
    }

    pub fn reset_search_focus_state(&mut self) {
        let search_nav = self.island.global::<crate::SearchNavigation>();
        search_nav.set_search_focused(false);
        search_nav.set_focus_input(false);
        search_nav.set_search_page_requested(false);
        search_nav.set_pending_search_text("".into());
    }

    pub fn hide_island(&mut self) {
        if !self.island_expanded {
            return;
        }

        self.island.set_visible_requested(false);
        self.island.window().request_redraw();

        self.island_visible = false;

        self.reset_search_focus_state();
        self.apply_keyboard_interactivity();
        self.ensure_animation_timer();
    }

    pub fn collapse_island(&mut self) {
        if !self.island_expanded {
            return;
        }

        // Shrink the height back to the compact size through the shared animation
        // path instead of snapping it instantly.
        self.height_target = COLLAPSED_HEIGHT;
        self.height_anim_from = self.height;
        self.height_anim_start = Instant::now();
        self.height_animating = true;

        self.island.set_visible_requested(false);
        self.island.window().request_redraw();
        self.island_visible = false;
        self.island_expanded = false;

        self.reset_search_focus_state();
        self.apply_keyboard_interactivity();
        self.ensure_animation_timer();
    }

    pub fn dismiss_after_launch(&mut self) {
        self.close_timer_pending = false;
        self.collapse_timer_pending = false;
        if let Some(token) = self.close_timer_token.take() {
            self.loop_handle.remove(token);
        }
        if let Some(token) = self.collapse_timer_token.take() {
            self.loop_handle.remove(token);
        }

        self.search_results_full.clear();
        self.search_results = slint::ModelRc::from(Vec::<slint::SharedString>::new().as_slice());
        self.island.set_search_results(self.search_results.clone());
        let search_nav = self.island.global::<crate::SearchNavigation>();
        search_nav.set_selected_index(-1);
        search_nav.set_window_start(0);
        search_nav.set_selected_result("".into());
        search_nav.set_search_text("".into());

        self.island_hovered = false;
        self.launch_dismissed = true;

        self.collapse_island();

        slint::platform::update_timers_and_animations();
        let _ = self.draw();
    }

    /// Super-key/Escape toggle (via the `--toggle` IPC command).
    pub fn toggle_island(&mut self) {
        if self.island_expanded {
            self.close_island_for_toggle();
            return;
        }
        self.hover_suppressed = false;
        self.show_island();
        eprintln!("[sierra_island] island shown (toggle)");
        slint::platform::update_timers_and_animations();
        let _ = self.draw();
    }

    /// Toggle-style close: collapse now and suppress hover-reopen until
    /// the pointer has left both surfaces, so closing while hovered does
    /// not immediately reopen on the next hover tick.
    pub fn close_island_for_toggle(&mut self) {
        if !self.island_expanded {
            return;
        }
        self.hover_suppressed = true;
        self.collapse_island();
        eprintln!("[sierra_island] island hidden (toggle/Escape)");
        slint::platform::update_timers_and_animations();
        let _ = self.draw();
    }

    pub fn update_hover(&mut self, now: Instant) {
        if self.hover_suppressed {
            if self.trigger_hovered || self.island_hovered {
                return;
            }
            self.hover_suppressed = false;
        }

        if self.launch_dismissed && !self.trigger_hovered {
            return;
        }

        let hovered = self.trigger_hovered || self.island_hovered;

        if hovered {
            self.show_island();
        } else if self.island_expanded {
            self.start_close(now);
        }
    }

    pub fn start_close(&mut self, _now: Instant) {
        if !self.island_expanded || self.close_timer_pending {
            return;
        }

        self.close_timer_pending = true;
    }

    pub fn recompute_refresh_rate(&mut self) {
        self.refresh_rate_mhz = self
            .output_state
            .outputs()
            .filter_map(|output| self.output_state.info(&output))
            .filter_map(|info| {
                info.modes
                    .iter()
                    .find(|m| m.current)
                    .map(|m| m.refresh_rate)
            })
            .filter(|&mhz| mhz > 0)
            .max()
            .unwrap_or(60000);
    }

    pub fn animation_timer_needed(&self) -> bool {
        self.height_animating || self.trigger_hovered || self.island_hovered || self.island_expanded
    }

    pub fn ensure_animation_timer(&mut self) {
        if self.animation_timer_token.is_some() {
            return;
        }
        if let Some(token) = crate::wayland::animation::install_animation_timer(&self.loop_handle) {
            self.animation_timer_token = Some(token);
        }
    }

    pub fn remove_animation_timer(&mut self) {
        if let Some(token) = self.animation_timer_token.take() {
            self.loop_handle.remove(token);
        }
    }
}
