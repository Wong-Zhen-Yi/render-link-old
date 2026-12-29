//! Desktop navigation, preferences and live guard topology.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) enum Page {
    #[default]
    Connections,
    Frames,
    Timeline,
    Jobs,
    Settings,
}

const PAGES: [(Page, &str, &str); 5] = [
    (
        Page::Connections,
        "Connections",
        "Pool computers and load guards",
    ),
    (Page::Frames, "Frames", "Inspect rendered image sequences"),
    (
        Page::Timeline,
        "Timeline",
        "Queue and execution times by computer",
    ),
    (
        Page::Jobs,
        "Jobs",
        "Jobs, logs, detected processes and outputs",
    ),
    (Page::Settings, "Settings", "Desktop preferences"),
];

const KEY: &str = "monitor-preferences";
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Preferences {
    start: Page,
    seconds: u64,
    animate: bool,
    keep_tray: bool,
    pub(super) thumbnails: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            start: Page::Connections,
            seconds: 5,
            animate: true,
            keep_tray: true,
            thumbnails: true,
        }
    }
}

impl Preferences {
    pub(super) fn interval(&self) -> Duration {
        Duration::from_secs(self.seconds.clamp(2, 30))
    }
}

pub(super) struct Peer {
    pub(super) device: String,
    pub(super) alias: String,
    pub(super) os: String,
    pub(super) response: Option<Duration>,
}

impl RendersView {
    pub(in crate::gui) fn load(storage: Option<&dyn eframe::Storage>) -> Self {
        let preferences: Preferences = storage
            .and_then(|s| eframe::get_value(s, KEY))
            .unwrap_or_default();
        Self {
            page: preferences.start,
            preferences,
            ..Default::default()
        }
    }

    pub(in crate::gui) fn save(&self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, KEY, &self.preferences);
    }

    pub(in crate::gui) fn keep_tray(&self) -> bool {
        self.preferences.keep_tray
    }

    pub(super) fn navigation(&mut self, ui: &mut Ui) -> bool {
        let mut refresh = false;
        ui.horizontal(|ui| {
            let wide = ui.available_width() > 650.0;
            ui.spacing_mut().item_spacing.x = if wide { 7.0 } else { 2.0 };
            for (page, label, hint) in PAGES {
                let selected = self.page == page;
                let mut button = Button::new(label).kind(Kind::Ghost).height(33.0);
                if wide {
                    button = button.icon(match page {
                        Page::Connections => Icon::Network,
                        Page::Frames => Icon::Frames,
                        Page::Timeline => Icon::Timeline,
                        Page::Jobs => Icon::Terminal,
                        Page::Settings => Icon::Gear,
                    });
                }
                let response = ui.add(button).on_hover_text(hint);
                if response.clicked() {
                    self.page = page;
                }
                if selected || response.hovered() {
                    ui.painter().line_segment(
                        [response.rect.left_bottom(), response.rect.right_bottom()],
                        Stroke::new(
                            2.0,
                            if selected {
                                theme::ACCENT
                            } else {
                                theme::LINE_STRONG
                            },
                        ),
                    );
                }
            }
            if !matches!(self.page, Page::Settings | Page::Jobs) {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    refresh = ui
                        .add(Button::icon_only(Icon::Refresh, "Refresh pool"))
                        .clicked();
                    if self.fast_job.is_running() || self.remote_job.is_running() {
                        ui.add(Spinner::default());
                    } else if ui.available_width() > 110.0
                        && let Some(time) = self.heard_fast
                    {
                        ui.weak(format!("Updated {}", ago(time.elapsed())));
                    }
                });
            }
        });
        ui.separator();
        ui.add_space(5.0);
        refresh
    }

    pub(super) fn settings(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical()
            .id_salt("settings")
            .show(ui, |ui| {
                let prefs = &mut self.preferences;
                ui.heading("Monitor preferences");
                ui.weak("Saved on this computer. These settings apply to the desktop monitor.");
                ui.add_space(12.0);
                ui.strong("Opening view");
                widgets::segmented(ui, &mut prefs.start, "Opening view", &PAGES[..4]);
                ui.add_space(10.0);
                ui.strong("Refresh interval");
                widgets::segmented(
                    ui,
                    &mut prefs.seconds,
                    "Refresh interval",
                    &[
                        (2, "2 seconds", "Frequent updates"),
                        (5, "5 seconds", "Default interval"),
                        (15, "15 seconds", "Fewer network requests"),
                        (30, "30 seconds", "Lowest polling frequency"),
                    ],
                );
                ui.weak("Checks local outputs and remote guards while the monitor is focused.");
                ui.add_space(10.0);
                ui.separator();
                ui.add(widgets::switch(
                    &mut prefs.animate,
                    "Animate active connections",
                ));
                ui.add(widgets::switch(
                    &mut prefs.thumbnails,
                    "Show image previews",
                ));
                if !prefs.thumbnails {
                    self.thumbs.clear();
                }
                ui.add(widgets::switch(
                    &mut prefs.keep_tray,
                    "Keep Render Link in the tray when closing the window",
                ));
                ui.weak("Closing the app leaves the load guard and detached jobs running.");
                ui.add_space(12.0);
                if ui.add(Button::new("Restore defaults")).clicked() {
                    *prefs = Preferences::default();
                }
            });
    }

    pub(super) fn on_node(&self, target: &str, name: &str) -> bool {
        target.eq_ignore_ascii_case(name)
            || self
                .peers
                .iter()
                .any(|p| p.device == name && p.alias.eq_ignore_ascii_case(target))
    }

    pub(super) fn computer_color(&self, target: &str, local: &str) -> Color32 {
        machine_color(&self.peers, target, local)
    }

    pub(super) fn connections(&mut self, ui: &mut Ui, local: &str, active: &[&PoolJobItem]) {
        if self.heard_fast.is_none() {
            empty_note(ui, "Checking pool computers…");
            return;
        }
        if self
            .selected_node
            .as_ref()
            .is_none_or(|name| name != local && !self.peers.iter().any(|p| p.device == *name))
        {
            self.selected_node = Some(local.to_owned());
        }
        let count = self.peers.len();
        ui.horizontal_wrapped(|ui| {
            ui.heading("Compute pool");
            let running = active.iter().filter(|j| j.status == "running").count();
            let waiting = active.iter().filter(|j| matches!(j.status.as_str(),"queued"|"waiting")).count();
            let paused = active.len()-running-waiting;
            ui.weak(format!(
                "{} of {} reporting    ·    {running} running    ·    {waiting} queued    ·    {paused} paused",
                self.guards.len(),
                count + 1
            ));
        });
        ui.add_space(4.0);
        let height = (count.max(1) as f32 * 134.0 + 20.0).max(205.0);
        let (canvas, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let painter = ui.painter_at(canvas);
        painter.rect_filled(canvas, 8, theme::BG);
        let clip = painter.clip_rect();
        let spacing = 19.0;
        let mut y = canvas.top()
            + 10.0
            + ((clip.top() - canvas.top()) / spacing).floor().max(0.0) * spacing;
        while y < clip.bottom() {
            let mut x = canvas.left() + 10.0;
            while x < canvas.right() {
                painter.circle_filled(pos2(x, y), 0.85, theme::LINE);
                x += spacing;
            }
            y += spacing;
        }
        let w = (canvas.width() * 0.36).clamp(184.0, 310.0);
        let size = vec2(w, 114.0);
        let origin = Rect::from_center_size(
            pos2(
                if count == 0 {
                    canvas.center().x
                } else {
                    canvas.left() + w / 2.0 + 18.0
                },
                canvas.center().y,
            ),
            size,
        );
        let mut nodes = vec![(local, origin, "")];
        for (index, peer) in self.peers.iter().enumerate() {
            let end = pos2(
                canvas.right() - w - 18.0,
                canvas.top() + height * (index as f32 + 0.5) / count as f32,
            );
            let start = origin.right_center();
            let color = self.computer_color(&peer.device, local);
            let connected = peer.response.is_some();
            let bend = vec2((end.x - start.x) * 0.52, 0.0);
            let curve = egui::epaint::CubicBezierShape::from_points_stroke(
                [start, start + bend, end - bend, end],
                false,
                Color32::TRANSPARENT,
                Stroke::new(
                    1.6,
                    if connected {
                        color.gamma_multiply(0.74)
                    } else {
                        theme::LINE_STRONG
                    },
                ),
            );
            if connected
                && self.preferences.animate
                && self
                    .guards
                    .get(&peer.device)
                    .is_some_and(|g| !g.running.is_empty())
                && ui.ctx().input(|i| i.focused)
            {
                let point = curve.sample(
                    ui.ctx()
                        .input(|i| (i.time / 3.0 + index as f64 * 0.37).fract() as f32),
                );
                painter.circle_filled(point, 7.0, color.gamma_multiply(0.20));
                painter.circle_filled(point, 3.5, color);
                ui.ctx().request_repaint_after(Duration::from_millis(60));
            }
            painter.add(curve);
            let label = peer.response.map_or_else(
                || "No reply".to_owned(),
                |time| format!("{} ms", time.as_millis()),
            );
            let tag = Rect::from_center_size(
                pos2((start.x + end.x) / 2.0, end.y - 18.0),
                vec2(76.0, 21.0),
            );
            painter.rect_filled(tag, 5, theme::RAISED);
            painter.text(
                tag.center(),
                Align2::CENTER_CENTER,
                label,
                theme::mono(11.0),
                theme::MUTED,
            );
            ui.interact(tag, ui.scope_id().with(("guard", index)), Sense::hover())
                .on_hover_text("Time to fetch the last guard snapshot, including address lookup");
            nodes.push((
                &peer.device,
                Rect::from_min_size(end - vec2(0.0, size.y / 2.0), size),
                &peer.os,
            ));
        }
        for (name, rect, os) in nodes {
            let snap = self.guards.get(name);
            let color = self.computer_color(name, local);
            let response = ui
                .interact(rect, ui.scope_id().with(("node", name)), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            if response.clicked() {
                self.selected_node = Some(name.into());
            }
            let selected = self.selected_node.as_deref() == Some(name);
            let fill = if selected {
                theme::PANEL.lerp_to_gamma(color, 0.09)
            } else if response.hovered() {
                theme::HOVER
            } else {
                theme::PANEL
            };
            painter.rect(
                rect,
                9,
                fill,
                Stroke::new(
                    1.3,
                    if selected || response.has_focus() {
                        color
                    } else {
                        theme::LINE_STRONG
                    },
                ),
                StrokeKind::Inside,
            );
            let start = rect.min + vec2(14.0, 12.0);
            let os = snap.map_or(os, |s| &s.os);
            let icon = if name.contains("book") || name.contains("laptop") {
                Icon::Laptop
            } else {
                Icon::Monitor
            };
            widgets::paint_icon(
                &painter,
                Rect::from_min_size(start, vec2(32.0, 32.0)),
                icon,
                color,
            );
            widgets::text(
                &painter,
                start + vec2(42.0, 0.0),
                Align2::LEFT_TOP,
                name,
                theme::semibold(14.0),
                theme::TEXT,
                w - 88.0,
            );
            let subtitle = if name == local {
                format!("{os} · This computer")
            } else {
                os.to_owned()
            };
            widgets::text(
                &painter,
                start + vec2(42.0, 20.0),
                Align2::LEFT_TOP,
                subtitle,
                theme::regular(11.5),
                theme::MUTED,
                w - 74.0,
            );
            let (label, dot) = guard_label(snap);
            let task = active.iter().find(|j| self.on_node(&j.computer, name));
            let summary = match (snap, task) {
                (Some(_), Some(j)) => format!(
                    "{} · {}",
                    if label == "Ready" || label == "Running jobs" {
                        &j.status
                    } else {
                        label
                    },
                    j.label
                ),
                _ => label.to_owned(),
            };
            painter.circle_filled(rect.right_top() + vec2(-16.0, 19.0), 4.0, dot);
            widgets::text(
                &painter,
                start + vec2(0.0, 45.0),
                Align2::LEFT_TOP,
                &summary,
                theme::regular(12.0),
                dot,
                w - 28.0,
            );
            if let Some(s) = snap {
                let info = match (s.ram_total_mib, s.ram_free_mib) {
                    (Some(total), Some(free)) if total > 0 => {
                        let used = total.saturating_sub(free);
                        let mut bar =
                            Rect::from_min_size(start + vec2(0.0, 86.0), vec2(w - 28.0, 4.0));
                        painter.rect_filled(bar, 2, theme::LINE_STRONG);
                        bar.set_width(bar.width() * used as f32 / total as f32);
                        painter.rect_filled(bar, 2, color);
                        format!("RAM   {} / {} used", format_mib(used), format_mib(total))
                    }
                    _ => "RAM unavailable".to_owned(),
                };
                widgets::text(
                    &painter,
                    start + vec2(0.0, 65.0),
                    Align2::LEFT_TOP,
                    info,
                    theme::regular(11.5),
                    theme::MUTED,
                    w - 28.0,
                );
            }
            response.on_hover_text(format!("{name} · {summary}"));
        }
        ui.add_space(8.0);
        let selected = self.selected_node.as_deref().unwrap_or(local);
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                self.computer_color(selected, local),
                RichText::new(selected).strong(),
            );
            if let Some(snap) = self.guards.get(selected) {
                if let Some(gpu) = &snap.gpu_name {
                    ui.label(gpu);
                }
                if let Some(vram) = snap.vram_free_mib {
                    ui.weak(format!("{} VRAM free", format_mib(vram)));
                }
                if let Some(ram) = snap.effective_ram_free_mib {
                    ui.weak(format!("{} RAM available", format_mib(ram)));
                }
            } else {
                ui.weak("Guard unavailable. Recent jobs may be out of date.");
            }
        });
        if let Some(snap) = self.guards.get(selected)
            && let Some(reason) = snap
                .waiting
                .first()
                .map(|j| j.reason.as_str())
                .or(snap.last_action.as_deref())
        {
            ui.colored_label(theme::AMBER, reason);
        }
        ui.separator();
    }
}

fn guard_label(snap: Option<&GuardSnapshot>) -> (&'static str, Color32) {
    let Some(s) = snap else {
        return ("Guard unavailable", theme::FAINT);
    };
    if s.pool_enabled == Some(false) {
        return (
            if s.running.is_empty() {
                "Pool off"
            } else {
                "Finishing jobs · Pool off"
            },
            theme::MUTED,
        );
    }
    if s.holding_new_jobs || matches!(s.state, GuardState::Holding | GuardState::Acting) {
        return ("Memory hold", theme::RED);
    }
    if s.state == GuardState::Warning {
        return ("Memory warning", theme::AMBER);
    }
    if !s.running.is_empty() {
        return ("Running jobs", theme::GREEN);
    }
    if !s.waiting.is_empty() {
        return ("Waiting for resources", theme::AMBER);
    }
    ("Ready", theme::GREEN)
}

pub(super) fn machine_color(peers: &[Peer], target: &str, local: &str) -> Color32 {
    if target.eq_ignore_ascii_case(local) {
        return theme::ACCENT;
    }
    let colors = [
        Color32::from_rgb(187, 157, 255),
        Color32::from_rgb(72, 210, 191),
        Color32::from_rgb(249, 153, 129),
        Color32::from_rgb(230, 146, 215),
    ];
    peers
        .iter()
        .position(|p| p.device.eq_ignore_ascii_case(target) || p.alias.eq_ignore_ascii_case(target))
        .map_or(theme::MUTED, |i| colors[i % colors.len()])
}
