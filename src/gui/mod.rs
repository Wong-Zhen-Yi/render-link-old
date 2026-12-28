//! Standalone desktop window for Render Link: live compute-pool jobs,
//! cross-machine load-guard status, local participation toggle, detected heavy
//! processes, and rendered-object browser.

mod pool_control;
mod renders;
mod task;
mod theme;
mod widgets;

use std::time::Duration;

use anyhow::Result;
use eframe::egui::{self, CornerRadius, RichText, Stroke, vec2};

/// Whether a graphical display is configured on Linux.
#[cfg(target_os = "linux")]
pub fn display_configured() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

pub fn run() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Render Link")
            .with_inner_size([1040.0, 700.0])
            .with_min_inner_size([640.0, 460.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Render Link",
        options,
        Box::new(|cc| Ok(Box::new(Gui::new(cc)?))),
    )
    .map_err(|e| anyhow::anyhow!("could not open Render Link window: {e}"))
}

pub(crate) struct Gui {
    rt: tokio::runtime::Runtime,
    local_name: String,
    guard_port: u16,
    renders: renders::RendersView,
    pool_control: pool_control::PoolControl,
}

impl Gui {
    pub(crate) fn new(cc: &eframe::CreationContext<'_>) -> Result<Self> {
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
            renders: renders::RendersView::default(),
            pool_control: pool_control::PoolControl::default(),
        })
    }

    pub(crate) fn local_device_name(&self) -> String {
        self.local_name.clone()
    }
}

impl eframe::App for Gui {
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
                            self.pool_control.show(ui, false);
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
