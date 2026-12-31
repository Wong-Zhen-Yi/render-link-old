//! Keep only the native tray and local participation check alive between windows.
//! Releasing the monitor also stops remote polling and works on Wayland, where
//! hiding an existing winit window is unsupported.
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use eframe::{UserEvent, egui};
use winit::{
    application::ApplicationHandler,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    platform::run_on_demand::EventLoopExtRunOnDemand,
    window::WindowId,
};

use super::{Gui, pool_control::PoolControl, window_options};
use crate::pool::participation::{JobScope, Status};

mod instance;
pub(super) use instance::Instance;
pub(crate) use instance::{close_for_restart, wait_for_desktop};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(any(windows, target_os = "macos"))]
#[path = "native.rs"]
mod platform;

const OPEN: &str = "Open Render Link";
const QUIT: &str = "Quit Render Link";
/// Fallback interval in tray-only idle mode for periodic update marker checks.
/// Tray clicks, instance raise/restart signals, and pool participation changes
/// all wake the event loop immediately via `Waker`.
const IDLE_POLL: Duration = Duration::from_secs(5);
const SLEEP_POLL: Duration = Duration::from_secs(1);

pub(super) type WakeFn = Arc<dyn Fn() + Send + Sync>;

/// Event-driven wakeup bridge shared across the native tray, background pool
/// status watcher, and single-instance watcher.
#[derive(Default)]
pub(super) struct Waker {
    proxy: Mutex<Option<EventLoopProxy<UserEvent>>>,
    ctx: Mutex<Option<egui::Context>>,
}

impl Waker {
    pub(super) fn set_proxy(&self, proxy: EventLoopProxy<UserEvent>) {
        if let Ok(mut guard) = self.proxy.lock() {
            *guard = Some(proxy);
        }
    }

    pub(super) fn set_ctx(&self, ctx: Option<egui::Context>) {
        if let Ok(mut guard) = self.ctx.lock() {
            *guard = ctx;
        }
    }

    pub(super) fn wake(&self) {
        if let Ok(guard) = self.ctx.lock()
            && let Some(ctx) = guard.as_ref()
        {
            ctx.request_repaint();
            return;
        }
        if let Ok(guard) = self.proxy.lock()
            && let Some(proxy) = guard.as_ref()
        {
            let _ = proxy.send_event(UserEvent::RequestRepaint {
                viewport_id: egui::ViewportId::ROOT,
                when: Instant::now(),
                cumulative_pass_nr: 0,
            });
        }
    }

    pub(super) fn as_fn(self: &Arc<Self>) -> WakeFn {
        let waker = Arc::clone(self);
        Arc::new(move || waker.wake())
    }
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Open,
    Set(bool),
    SetScope(JobScope),
    ToggleSleep,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MenuState {
    status: &'static str,
    enabled: Option<bool>,
    job_scope: Option<JobScope>,
    sleep_armed: bool,
}

impl MenuState {
    pub(super) fn new(status: Option<&Status>, saving: bool, error: bool) -> Self {
        Self::with_sleep(status, saving, error, None, false)
    }

    pub(super) fn with_sleep(
        status: Option<&Status>,
        saving: bool,
        error: bool,
        sleep_status: Option<&'static str>,
        sleep_armed: bool,
    ) -> Self {
        let label = if let Some(sleep_label) = sleep_status {
            sleep_label
        } else {
            match status {
                _ if saving => "Updating compute pool…",
                _ if error => "Pool unavailable · Open for details",
                None => "Checking compute pool…",
                Some(s) if s.worker_update_required => "Worker update required",
                Some(s) => match (s.enabled, s.job_scope.is_simple_only(), s.finishing) {
                    (true, true, true) => "Pool on (Simple only) · Running jobs",
                    (true, true, false) => "Pool on (Simple only) · Ready",
                    (true, false, true) => "Pool on · Running jobs",
                    (true, false, false) => "Pool on · Ready",
                    (false, _, true) => "Pool off · Finishing jobs",
                    (false, _, false) => "Pool off · No new jobs",
                },
            }
        };
        Self {
            status: label,
            enabled: status.filter(|_| !saving && !error).map(|s| s.enabled),
            job_scope: status.filter(|_| !saving && !error).map(|s| s.job_scope),
            sleep_armed,
        }
    }

    fn sleep_toggle(&self) -> &'static str {
        if self.sleep_armed {
            "Cancel sleep after renders"
        } else {
            "Sleep after renders"
        }
    }

    fn toggle(&self) -> &'static str {
        match self.enabled {
            Some(true) => "Leave compute pool",
            Some(false) => "Join compute pool",
            None => "Compute pool",
        }
    }

    fn scope_toggle(&self) -> &'static str {
        match self.job_scope {
            Some(JobScope::SimpleOnly) => "Allow all pool jobs",
            Some(JobScope::All) => "Simple jobs only (≤2.5 GiB RAM)",
            None => "Job scope",
        }
    }

    fn next_scope(&self) -> Option<JobScope> {
        self.job_scope.map(|scope| match scope {
            JobScope::All => JobScope::SimpleOnly,
            JobScope::SimpleOnly => JobScope::All,
        })
    }
}

// A cube with three solid faces, readable even at notification-area sizes.
pub(super) fn icon() -> egui::IconData {
    let mut rgba = Vec::with_capacity(32 * 32 * 4);
    for y in 0..32_i32 {
        for x in 0..32_i32 {
            let dx = (2 * x - 31).abs();
            let pixel = if dx > 27
                || (2 * y - 31).abs() * 2 + dx > 58
                || (4 * y - 60 + dx).abs() < 5
                || (y >= 15 && dx < 3)
            {
                [0; 4]
            } else if 4 * y + dx < 60 {
                [146, 196, 255, 255]
            } else if x < 16 {
                [71, 135, 239, 255]
            } else {
                [98, 88, 206, 255]
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    egui::IconData {
        rgba,
        width: 32,
        height: 32,
    }
}

#[derive(Default)]
pub(super) struct Desktop {
    pub(super) pool: PoolControl,
    pub(super) sleep: super::sleep::SleepAfterRenders,
    pub(super) updates: super::updates::Updates,
    pub(super) waker: Arc<Waker>,
    instance: Option<Instance>,
    tray: Option<platform::Tray>,
    last: Option<MenuState>,
    pub(super) quit: bool,
}

impl Desktop {
    fn menu_state(&self) -> MenuState {
        let base = self.pool.tray_state();
        let now = Instant::now();
        MenuState {
            status: self.sleep.tray_status(now).unwrap_or(base.status),
            sleep_armed: self.sleep.is_armed(),
            ..base
        }
    }

    fn poll(&mut self, ctx: &egui::Context, visible: bool) -> bool {
        if self.instance.as_ref().is_some_and(Instance::closing) {
            self.quit = true;
            return false;
        }
        self.updates.poll(ctx, visible);
        if self.updates.restart.is_some() {
            self.quit = true;
            return false;
        }
        self.pool.poll(
            &self.waker,
            self.instance.as_ref().map(Instance::request_path),
        );
        self.sleep.poll(ctx, &mut self.pool);
        let mut open = self.instance.as_ref().is_some_and(Instance::take_request);
        let mut actions = Vec::new();
        if let Some(tray) = &self.tray {
            while let Some(action) = tray.next() {
                actions.push(action);
            }
        } else {
            return open;
        }
        for action in actions {
            match action {
                Action::Open => open = true,
                Action::Set(enabled) => self.pool.set_enabled(ctx, enabled),
                Action::SetScope(scope) => self.pool.set_job_scope(ctx, scope),
                Action::ToggleSleep => self.sleep.toggle(ctx, &mut self.pool),
                Action::Quit => self.quit = true,
            }
        }
        let state = self.menu_state();
        if let Some(tray) = &mut self.tray {
            if self.last != Some(state) {
                tray.update(state);
                self.last = Some(state);
            }
            if tray.closed() {
                self.tray = None;
                open = true;
            }
        }
        open
    }

    pub(super) fn monitor_logic(&mut self, ctx: &egui::Context) {
        let open = self.poll(ctx, true);
        if self.quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if open {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }
}

struct Idle {
    desktop: Rc<RefCell<Desktop>>,
    ctx: egui::Context,
    open: bool,
}

impl ApplicationHandler<UserEvent> for Idle {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let mut desktop = self.desktop.borrow_mut();
        // The native menu bar can only be created after AppKit has started.
        if desktop.tray.is_none() {
            match platform::Tray::new(desktop.menu_state(), desktop.waker.as_fn()) {
                Ok(tray) => desktop.tray = Some(tray),
                Err(e) => {
                    log::warn!("Tray unavailable, opening the monitor instead: {e:#}");
                    self.open = true;
                }
            }
        }
        if self.open {
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: UserEvent) {}

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let mut desktop = self.desktop.borrow_mut();
        self.open |= desktop.poll(&self.ctx, false);
        if self.open || desktop.quit {
            event_loop.exit();
        } else {
            let wait = if desktop.sleep.is_armed() {
                SLEEP_POLL
            } else {
                IDLE_POLL
            };
            event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now() + wait));
        }
    }
}

pub(super) fn run(open: bool, skip_checks: bool) -> Result<()> {
    let instance = if let Some(home) = crate::pool::home_dir() {
        match Instance::claim(&home.join(".cache/render-link"), open) {
            Ok(None) => return Ok(()),
            Ok(instance) => instance,
            Err(e) => {
                log::warn!("Could not share the desktop instance: {e}");
                None
            }
        }
    } else {
        None
    };
    let waker = Arc::new(Waker::default());
    let desktop = Rc::new(RefCell::new(Desktop {
        instance,
        waker: Arc::clone(&waker),
        updates: super::updates::Updates::load(skip_checks),
        ..Default::default()
    }));
    let mut events = EventLoop::<UserEvent>::with_user_event().build()?;
    waker.set_proxy(events.create_proxy());
    let mut idle = Idle {
        desktop: desktop.clone(),
        ctx: egui::Context::default(),
        open,
    };
    loop {
        waker.set_ctx(None);
        events.run_app_on_demand(&mut idle)?;
        if !idle.open || desktop.borrow().quit {
            break;
        }
        idle.open = false;
        let waker_for_gui = Arc::clone(&waker);
        let desktop_for_gui = Rc::clone(&desktop);
        let mut monitor = eframe::create_native(
            "Render Link",
            window_options(),
            Box::new(move |cc| {
                waker_for_gui.set_ctx(Some(cc.egui_ctx.clone()));
                Ok(Box::new(Gui::new(cc, desktop_for_gui)?))
            }),
            &events,
        );
        events.run_app_on_demand(&mut monitor)?;
        waker.set_ctx(None);
        let state = desktop.borrow();
        if state.quit || state.tray.is_none() {
            break;
        }
    }
    let restart = desktop.borrow_mut().updates.restart.take();
    if let Some((exe, visible)) = restart {
        drop(idle);
        drop(desktop);
        drop(events);
        crate::update::restart(&exe, &[if visible { "gui" } else { "tray" }])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_reports_draining_and_disables_actions_until_status_is_known() {
        let mut status = Status {
            enabled: false,
            job_scope: JobScope::All,
            simple_limits: crate::pool::workloads::SimpleJobLimits::DEFAULT,
            finishing: true,
            worker_update_required: false,
        };
        let draining = MenuState::new(Some(&status), false, false);
        assert_eq!(draining.status, "Pool off · Finishing jobs");
        assert_eq!(draining.toggle(), "Join compute pool");
        status.enabled = true;
        let running = MenuState::new(Some(&status), false, false);
        assert_eq!(running.status, "Pool on · Running jobs");
        assert_eq!(running.toggle(), "Leave compute pool");
        assert_eq!(running.next_scope(), Some(JobScope::SimpleOnly));
        status.job_scope = JobScope::SimpleOnly;
        let simple = MenuState::new(Some(&status), false, false);
        assert_eq!(simple.status, "Pool on (Simple only) · Running jobs");
        assert_eq!(simple.scope_toggle(), "Allow all pool jobs");
        assert_eq!(simple.next_scope(), Some(JobScope::All));
        assert_eq!(MenuState::new(Some(&status), true, false).enabled, None);
        assert_eq!(MenuState::new(None, false, false).enabled, None);
        assert_eq!(MenuState::new(None, false, true).enabled, None);
        status.worker_update_required = true;
        assert_eq!(
            MenuState::new(Some(&status), false, false).status,
            "Worker update required"
        );
    }
}
