//! Standalone desktop window for Render Link: live compute-pool jobs,
//! cross-machine load-guard status, local participation toggle, detected heavy
//! processes, and rendered-object browser.

mod pool_control;
mod renders;
mod task;
mod theme;
mod tray;
mod widgets;

use std::{cell::RefCell, rc::Rc, time::Duration};

use anyhow::Result;
use eframe::egui::{self, CornerRadius, RichText, Stroke, vec2};

/// Whether a graphical display is configured on Linux.
#[cfg(target_os = "linux")]
pub fn display_configured() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

pub fn run() -> Result<()> {
    tray::run(true)
}

pub fn run_tray() -> Result<()> {
    tray::run(false)
}

fn window_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Render Link")
            .with_icon(tray::icon())
            .with_inner_size([1040.0, 700.0])
            .with_min_inner_size([640.0, 460.0]),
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
            .thread_keep_alive(Duration::from_secs(10))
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
        let active_count = self.renders.active_badge_count();

        egui::Panel::top("render-link-header")
            .frame(
                egui::Frame::NONE
                    .fill(theme::RAIL)
                    .inner_margin(egui::Margin::symmetric(16, 10))
                    .stroke(Stroke::new(1.0, theme::LINE)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Render Link")
                            .font(theme::semibold(16.0))
                            .color(theme::TEXT),
                    );
                    ui.label(RichText::new(&self.local_name).small().color(theme::FAINT));
                    if active_count > 0 {
                        let badge = format!("{active_count} active");
                        widgets::pill(ui, &badge, theme::ACCENT, theme::ACCENT_SOFT);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                            self.desktop.borrow_mut().pool.show(ui, false);
                        });
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ui, |ui| {
                let card_rect = ui.available_rect_before_wrap();
                ui.painter().rect(
                    card_rect,
                    CornerRadius::same(10),
                    theme::PANEL,
                    Stroke::new(1.0, theme::LINE),
                    egui::StrokeKind::Inside,
                );
                self.renders_well(ui, card_rect);
            });
    }
}
