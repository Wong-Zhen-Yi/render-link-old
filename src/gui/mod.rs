//! Standalone desktop window for Render Link: live compute-pool jobs,
//! cross-machine load-guard status, per-computer participation toggles, detected heavy
//! processes, and rendered-object browser.

mod pool_control;
mod renders;
mod sleep;
mod task;
mod theme;
mod tray;
mod updates;
mod widgets;

use std::{cell::RefCell, rc::Rc, time::Duration};

use anyhow::Result;
use eframe::egui;

/// Whether a graphical display is configured on Linux.
#[cfg(target_os = "linux")]
pub fn display_configured() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

pub(crate) use tray::{close_for_restart, wait_for_desktop};

pub(crate) fn start(tray_only: bool, skip_checks: bool) -> Result<()> {
    tray::run(!tray_only, skip_checks)
}

pub fn run() -> Result<()> {
    start(false, false)
}

pub fn run_tray() -> Result<()> {
    start(true, false)
}

const DEFAULT_WINDOW_SIZE: [f32; 2] = [1240.0, 760.0];
const MIN_WINDOW_SIZE: [f32; 2] = [640.0, 460.0];

fn clamp_initial_viewport(vb: egui::ViewportBuilder) -> egui::ViewportBuilder {
    let min = vb
        .min_inner_size
        .unwrap_or(egui::Vec2::from(MIN_WINDOW_SIZE));
    let size = match vb.inner_size {
        Some(s) if s.x.is_finite() && s.y.is_finite() => s.max(min),
        _ => egui::Vec2::from(DEFAULT_WINDOW_SIZE).max(min),
    };
    vb.with_inner_size(size).with_min_inner_size(min)
}

fn window_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Render Link")
            .with_icon(tray::icon())
            .with_inner_size(DEFAULT_WINDOW_SIZE)
            .with_min_inner_size(MIN_WINDOW_SIZE),
        persist_window: true,
        window_builder: Some(Box::new(clamp_initial_viewport)),
        ..Default::default()
    }
}

pub(crate) struct Gui {
    rt: tokio::runtime::Runtime,
    local_name: String,
    guard_port: u16,
    renders: renders::RendersView,
    desktop: Rc<RefCell<tray::Desktop>>,
}

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>, desktop: Rc<RefCell<tray::Desktop>>) -> Result<Self> {
        theme::apply(&cc.egui_ctx);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(8)
            .thread_keep_alive(Duration::from_secs(60))
            .enable_all()
            .build()?;
        Ok(Self {
            rt,
            local_name: crate::util::local_hostname(),
            guard_port: crate::pool::guard::DEFAULT_GUARD_PORT,
            renders: renders::RendersView::load(cc.storage),
            desktop,
        })
    }

    pub(crate) fn local_device_name(&self) -> String {
        self.local_name.clone()
    }
}

impl eframe::App for Gui {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        self.renders.save(storage);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if !self.renders.keep_tray() {
            self.desktop.borrow_mut().quit = true;
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.desktop.borrow_mut().monitor_logic(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(theme::PANEL))
            .show(ui, |ui| {
                self.renders_well(ui, ui.available_rect_before_wrap())
            });
    }
}
