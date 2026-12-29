//! Desktop navigation, preferences and live guard topology.
use super::*;
use crate::gui::pool_control::PoolControl;
use crate::pool::participation;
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

pub(super) const PAGES: [(Page, &str, &str); 5] = [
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

#[derive(Clone, Debug)]
pub(super) struct Peer {
    pub(super) device: String,
    pub(super) alias: String,
    pub(super) os: String,
    pub(super) response: Option<Duration>,
    pub(super) configured: bool,
}

#[derive(Clone, Copy)]
pub(super) enum RemoteSwitchTarget {
    Enabled(bool),
    Scope(participation::JobScope),
}

pub(super) struct RemoteSwitch {
    pub(super) target: RemoteSwitchTarget,
    pub(super) task: BgTask<anyhow::Result<participation::Status>>,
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

    pub(super) fn settings(&mut self, ui: &mut Ui, updates: &mut crate::gui::updates::Updates) {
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
                if ui.add(Button::new("Restore monitor defaults")).clicked() {
                    *prefs = Preferences::default();
                }
                ui.add_space(10.0);
                ui.separator();
                updates.show(ui);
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

    pub(super) fn jobs_on_node<'a>(
        &self,
        active: &[&'a PoolJobItem],
        name: &str,
    ) -> Vec<&'a PoolJobItem> {
        active
            .iter()
            .copied()
            .filter(|job| self.on_node(&job.computer, name))
            .collect()
    }

    // Node zero is this computer, followed by the peers in display order. Use
    // only live guard records so a completed job in cached history cannot draw a link.
    fn dispatches(&self, local: &str) -> std::collections::BTreeSet<(usize, usize)> {
        let mut routes = std::collections::BTreeSet::new();
        let names = || std::iter::once(local).chain(self.peers.iter().map(|p| p.device.as_str()));
        for (to, name) in names().enumerate() {
            let Some(snap) = self.guards.get(name) else {
                continue;
            };
            let senders = snap
                .running
                .iter()
                .filter_map(|j| j.submitted_by.as_deref())
                .chain(
                    snap.waiting
                        .iter()
                        .filter_map(|j| j.submitted_by.as_deref()),
                );
            for sender in senders.filter(|s| !s.is_empty()) {
                let from = names().position(|node| {
                    self.on_node(sender, node)
                        || self
                            .guards
                            .get(node)
                            .is_some_and(|s| sender.eq_ignore_ascii_case(&s.node))
                });
                if let Some(from) = from
                    && from != to
                {
                    routes.insert((from, to));
                }
            }
        }
        routes
    }

    pub(super) fn poll_switches(&mut self) {
        self.switches.retain(|name, switch| {
            let result = match switch.task.poll_state() {
                PollState::Pending => return true,
                PollState::Ready(result) => result,
                PollState::Closed => Err(anyhow::anyhow!("Connection interrupted")),
            };
            // Discard any survey started before the change. Keep the switch
            // disabled until a fresh guard reading confirms the CLI response.
            self.fast_job.clear();
            self.asked_fast = None;
            match result {
                Err(err) => {
                    self.switch_errors.insert(name.clone(), format!("Could not confirm pool change on {name}. {err:#}"));
                    false
                }
                Ok(status) => {
                    if status.worker_update_required {
                        self.switch_errors.insert(name.clone(), format!("Update the worker on {name} when idle. Older workers may still accept jobs or stall the queue."));
                    }
                    true
                }
            }
        });
    }

    pub(super) fn confirm_switches(&mut self) {
        self.switches.retain(|name, switch| {
            if switch.task.is_running() {
                return true;
            }
            let confirmed = match switch.target {
                RemoteSwitchTarget::Enabled(enabled) => {
                    self.guards.get(name).and_then(|s| s.pool_enabled) == Some(enabled)
                }
                RemoteSwitchTarget::Scope(scope) => {
                    self.guards.get(name).and_then(|s| s.job_scope) == Some(scope)
                }
            };
            if !confirmed {
                self.switch_errors.insert(name.clone(), format!("The guard on {name} did not confirm the new pool setting. Refresh to check it."));
            }
            false
        });
    }

    fn connection_map(
        &mut self,
        ui: &mut Ui,
        local: &str,
        active: &[&PoolJobItem],
        pool: &PoolControl,
    ) -> Option<(String, bool)> {
        let mut change = None;
        const HEIGHT: f32 = 198.0;
        const GAP: f32 = 16.0;
        let rows = self.peers.len().max(1) as f32;
        let height = rows * (HEIGHT + GAP) + GAP;
        let (canvas, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        let painter = ui.painter_at(canvas);
        painter.rect(
            canvas,
            10,
            theme::BG,
            Stroke::new(1.0, theme::LINE),
            StrokeKind::Inside,
        );
        let clip = painter.clip_rect();
        let spacing = 18.0;
        let mut y = canvas.top()
            + 12.0
            + ((clip.top() - canvas.top()) / spacing).floor().max(0.0) * spacing;
        while y < clip.bottom().min(canvas.bottom() - 6.0) {
            let mut x = canvas.left() + 12.0;
            while x < canvas.right() - 6.0 {
                painter.circle_filled(pos2(x, y), 0.85, theme::LINE);
                x += spacing;
            }
            y += spacing;
        }

        // Reserve room for the link and its response time even with the inspector open.
        let inner = canvas.shrink(GAP);
        let link_width = (inner.width() * 0.18).clamp(88.0, 160.0);
        let width = ((inner.width() - link_width) / 2.0).clamp(1.0, 338.0);
        let size = vec2(width, HEIGHT);
        let origin = if self.peers.is_empty() {
            Rect::from_center_size(inner.center(), vec2(inner.width().min(338.0), HEIGHT))
        } else {
            Rect::from_center_size(inner.left_center() + vec2(width / 2.0, 0.0), size)
        };
        let mut nodes = vec![(local, origin, std::env::consts::OS)];
        for (index, peer) in self.peers.iter().enumerate() {
            let top = inner.top() + index as f32 * (HEIGHT + GAP);
            let rect = Rect::from_min_size(pos2(inner.right() - width, top), size);
            nodes.push((&peer.device, rect, &peer.os));
        }
        let routes = self.dispatches(local);
        for &(from, to) in &routes {
            let both = routes.contains(&(to, from));
            if both && from > to {
                continue;
            }
            let first = from.min(to);
            let second = from.max(to);
            let peer = &self.peers[second - 1];
            let local_link = first == 0;
            let start = if local_link {
                origin.right_center()
            } else {
                nodes[first].1.left_center()
            };
            let end = nodes[second].1.left_center();
            paint_link(
                ui,
                &painter,
                [start, end],
                local_link.then_some(peer),
                self.computer_color(&peer.device, local),
                [both || to == first, both || to == second],
                self.preferences.animate,
            );
        }
        for (name, rect, os) in nodes {
            if !clip.intersects(rect.expand(6.0)) {
                continue;
            }
            let response = ui
                .interact(rect, ui.scope_id().with(("node", name)), Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            if response.clicked() {
                self.selected_node = Some(name.into());
            }
            let selected = self.selected_node.as_deref() == Some(name);
            let snap = self.guards.get(name);
            let dimmed = inactive(snap);
            let color = if dimmed {
                theme::FAINT
            } else {
                self.computer_color(name, local)
            };
            let jobs = self.jobs_on_node(active, name);
            let (summary, status_color) = Workload::summary(snap, &jobs);
            response.widget_info(|| {
                egui::WidgetInfo::selected(
                    egui::Role::RadioButton,
                    ui.is_enabled(),
                    selected,
                    format!("{name}, {summary}"),
                )
            });
            let fill = if dimmed {
                theme::PANEL
            } else if response.hovered() {
                theme::HOVER
            } else if selected {
                theme::RAIL.lerp_to_gamma(color, 0.06)
            } else {
                theme::RAIL
            };
            let stroke = if selected || response.has_focus() {
                Stroke::new(1.5, color)
            } else if response.hovered() {
                Stroke::new(1.0, theme::CONTROL_BORDER)
            } else {
                Stroke::new(1.0, theme::LINE_STRONG)
            };
            painter.rect(rect, 10, fill, stroke, StrokeKind::Inside);
            let mut painter = painter.clone();
            if dimmed {
                painter.multiply_opacity(0.72);
            }
            let body = rect.shrink(15.0);
            let os = snap.map_or(os, |s| s.os.as_str());
            let is_local = name == local;
            let is_configured = self.peers.iter().any(|p| p.device == name && p.configured);
            let enabled = if is_local {
                pool.enabled()
            } else if is_configured {
                snap.and_then(|s| s.pool_enabled)
            } else {
                None
            };
            let saving = if is_local {
                pool.saving()
            } else {
                self.switches.contains_key(name)
            };
            let mut header = body;
            if let Some(enabled) = enabled {
                let control =
                    Rect::from_center_size(body.right_top() + vec2(-14.0, 19.0), vec2(40.0, 32.0));
                header.max.x = control.left() - 4.0;
                let hint = if saving {
                    format!("Updating compute pool on {name}…")
                } else if enabled {
                    format!(
                        "Turn off compute pool on {name}. Running jobs finish. Queued and new jobs are blocked."
                    )
                } else {
                    format!("Turn on compute pool on {name} to accept jobs.")
                };
                if widgets::card_switch(ui, control, name, enabled, !saving)
                    .on_hover_text(hint)
                    .clicked()
                    && !saving
                {
                    change = Some((name.to_owned(), !enabled));
                }
            }
            paint_machine_header(&painter, header, name, os, is_local, color);
            let status = body.left_top() + vec2(5.0, 58.0);
            painter.circle_filled(status, 7.0, status_color.gamma_multiply(0.15));
            painter.circle_filled(status, 3.5, status_color);
            widgets::text(
                &painter,
                status + vec2(12.0, 0.0),
                Align2::LEFT_CENTER,
                if saving {
                    "Updating compute pool…"
                } else {
                    &summary
                },
                theme::semibold(12.0),
                if saving { theme::MUTED } else { status_color },
                body.width() - 17.0,
            );
            if let Some(s) = snap {
                paint_resources(&painter, body, s, color);
            } else {
                widgets::text(
                    &painter,
                    body.left_top() + vec2(0.0, 82.0),
                    Align2::LEFT_TOP,
                    "Check the remote load guard.",
                    theme::regular(12.0),
                    theme::MUTED,
                    body.width(),
                );
            }
            response.on_hover_ui(|ui| {
                ui.strong(name);
                ui.colored_label(status_color, &summary);
                if jobs.len() > 1 || guard_issue(snap).is_some() {
                    for job in jobs.iter().take(6) {
                        ui.label(format!("{} · {}", job.status, job.label));
                    }
                    if jobs.len() > 6 {
                        ui.weak(format!("{} more jobs", jobs.len() - 6));
                    }
                }
            });
        }
        change
    }

    pub(super) fn connections(
        &mut self,
        ui: &mut Ui,
        local: &str,
        active: &[&PoolJobItem],
        pool: &mut PoolControl,
        rt: &tokio::runtime::Handle,
    ) {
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
            let Workload { running, waiting, paused } = Workload::new(active);
            ui.weak(format!(
                "{} of {} reporting    ·    {running} running    ·    {waiting} queued    ·    {paused} paused",
                self.guards.len(),
                count + 1
            ));
        });
        if let Some(join) = &self.latest_join
            && now_ms().saturating_sub(join.observed_ms) < 60_000
        {
            ui.colored_label(theme::GREEN, join.message());
        }
        ui.add_space(4.0);
        if let Some((name, enabled)) = self.connection_map(ui, local, active, pool) {
            if name == local {
                pool.set_enabled(ui.ctx(), enabled);
            } else {
                self.switch_errors.remove(&name);
                let device = name.clone();
                let task = BgTask::spawn(rt, ui.ctx(), async move {
                    participation::set_remote(&device, enabled).await
                });
                self.switches.insert(
                    name,
                    RemoteSwitch {
                        target: RemoteSwitchTarget::Enabled(enabled),
                        task,
                    },
                );
            }
        }
        self.switch_errors.retain(|_, error| {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(theme::AMBER, error.as_str());
                !ui.small_button("Dismiss").clicked()
            })
            .inner
        });
        ui.add_space(8.0);
        if self.workspace.inspector {
            return;
        }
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

pub(super) struct Workload {
    pub running: usize,
    pub waiting: usize,
    pub paused: usize,
}

impl Workload {
    pub(super) fn new(active: &[&PoolJobItem]) -> Self {
        let running = active.iter().filter(|j| j.status == "running").count();
        let paused = active.iter().filter(|j| j.status == "paused").count();
        Self {
            running,
            paused,
            waiting: active.len() - running - paused,
        }
    }

    pub(super) fn status(&self, snap: Option<&GuardSnapshot>) -> (&'static str, Color32) {
        guard_issue(snap).unwrap_or_else(|| self.activity())
    }

    fn activity(&self) -> (&'static str, Color32) {
        if self.running > 0 {
            ("Running jobs", theme::GREEN)
        } else if self.paused > 0 {
            ("Paused", theme::AMBER)
        } else if self.waiting > 0 {
            ("Waiting for resources", theme::AMBER)
        } else {
            ("Ready", theme::GREEN)
        }
    }

    pub(super) fn summary(
        snap: Option<&GuardSnapshot>,
        jobs: &[&PoolJobItem],
    ) -> (String, Color32) {
        if let Some((label, color)) = guard_issue(snap) {
            return (label.to_owned(), color);
        }
        let work = Self::new(jobs);
        let (label, color) = work.activity();
        let simple_only = snap
            .is_some_and(|s| s.job_scope == Some(crate::pool::participation::JobScope::SimpleOnly));
        if jobs.is_empty() {
            return (
                if simple_only {
                    format!("{label} · Simple only")
                } else {
                    label.to_owned()
                },
                color,
            );
        }
        if let [job] = jobs {
            let state = match job.status.as_str() {
                "running" => "Running",
                "paused" => "Paused",
                _ => "Queued",
            };
            return (format!("{state} · {}", job.label), color);
        }
        let summary = [
            (work.running, "running"),
            (work.waiting, "queued"),
            (work.paused, "paused"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, state)| format!("{count} {state}"))
        .collect::<Vec<_>>()
        .join("  ·  ");
        (summary, color)
    }
}

fn paint_machine_header(
    p: &egui::Painter,
    body: Rect,
    name: &str,
    os: &str,
    local: bool,
    color: Color32,
) {
    let os = match os {
        "linux" => "Linux",
        "windows" => "Windows",
        "macos" => "macOS",
        other => other,
    };
    let subtitle = if local {
        format!("{os}  ·  This computer")
    } else {
        os.to_owned()
    };
    let icon = if name.contains("book") || name.contains("laptop") {
        Icon::Laptop
    } else {
        Icon::Monitor
    };
    let title = if body.width() < 188.0 {
        body.min
    } else {
        let tile = Rect::from_min_size(body.min, vec2(38.0, 38.0));
        p.rect_filled(tile, 9, color.gamma_multiply(0.13));
        widgets::paint_icon(p, tile.shrink(5.0), icon, color);
        tile.right_top() + vec2(11.0, 0.0)
    };
    let width = body.right() - title.x;
    widgets::text(
        p,
        title,
        Align2::LEFT_TOP,
        name,
        theme::semibold(14.0),
        theme::TEXT,
        width,
    );
    widgets::text(
        p,
        title + vec2(0.0, 21.0),
        Align2::LEFT_TOP,
        subtitle,
        theme::regular(11.5),
        theme::MUTED,
        width,
    );
}

pub(super) fn inactive(snap: Option<&GuardSnapshot>) -> bool {
    snap.is_none_or(|s| s.pool_enabled == Some(false))
}

fn paint_resources(p: &egui::Painter, body: Rect, snap: &GuardSnapshot, color: Color32) {
    let memory = |total: Option<u64>, free: Option<u64>| {
        let total = total.filter(|&mib| mib > 0)?;
        let used = total.saturating_sub(free?);
        Some((
            format!("{} / {}", format_mib(used), format_mib(total)),
            used as f32 / total as f32,
        ))
    };
    let cpu = snap
        .cpu_percent
        .filter(|&v| v <= 100)
        .map(|v| (format!("{v}%"), v as f32 / 100.0));
    let rows = [
        (Icon::Cpu, "CPU", cpu),
        (
            Icon::Ram,
            "RAM",
            memory(snap.ram_total_mib, snap.ram_free_mib),
        ),
        (
            Icon::Gpu,
            "VRAM",
            memory(snap.vram_total_mib, snap.vram_free_mib),
        ),
    ];
    for (index, (icon, label, usage)) in rows.into_iter().enumerate() {
        let top = body.top() + 77.0 + index as f32 * 34.0;
        let tile = Rect::from_min_size(pos2(body.left(), top), vec2(23.0, 23.0));
        widgets::paint_icon(
            p,
            tile,
            icon,
            if usage.is_some() { color } else { theme::FAINT },
        );
        let start = tile.right_top() + vec2(9.0, 0.0);
        p.text(
            start,
            Align2::LEFT_TOP,
            label,
            theme::regular(11.5),
            theme::MUTED,
        );
        let width = body.right() - start.x;
        let (text, ink) = if let Some((value, fraction)) = usage {
            let mut bar = Rect::from_min_size(start + vec2(0.0, 20.0), vec2(width, 4.0));
            p.rect_filled(bar, 2, theme::LINE_STRONG);
            if fraction > 0.0 {
                bar.set_width(width * fraction);
                p.rect_filled(bar, 2, color);
            }
            (value, theme::TEXT)
        } else if label == "VRAM" && snap.os == "macos" && snap.gpu_name.is_some() {
            ("Unified".to_owned(), theme::MUTED)
        } else {
            ("Unavailable".to_owned(), theme::FAINT)
        };
        widgets::text(
            p,
            pos2(body.right(), top),
            Align2::RIGHT_TOP,
            text,
            theme::semibold(11.5),
            ink,
            width - 37.0,
        );
    }
}

fn paint_link(
    ui: &Ui,
    p: &egui::Painter,
    [start, end]: [egui::Pos2; 2],
    local_peer: Option<&Peer>,
    color: Color32,
    [to_start, to_end]: [bool; 2],
    animate: bool,
) {
    // Peer-to-peer work curves through the space to the left of both cards.
    let bend = if local_peer.is_some() {
        (end.x - start.x) * 0.56
    } else {
        68.0
    };
    let start_sign = if local_peer.is_some() { 1.0 } else { -1.0 };
    let curve = egui::epaint::CubicBezierShape::from_points_stroke(
        [
            start,
            start + vec2(start_sign * bend, 0.0),
            end - vec2(bend, 0.0),
            end,
        ],
        false,
        Color32::TRANSPARENT,
        Stroke::new(1.8, color.gamma_multiply(0.8)),
    );
    let moving = animate
        && ui.ctx().input(|i| i.focused)
        && p.clip_rect().intersects(Rect::from_two_pos(start, end));
    let phase = ui.ctx().input(|i| (i.time / 2.4).fract() as f32);
    for (forward, show) in [(true, to_end), (false, to_start)] {
        if !show {
            continue;
        }
        let tip = if forward { end } else { start };
        let sign = if forward { 1.0 } else { -start_sign };
        let base = tip - vec2(11.0 * sign, 0.0);
        p.add(egui::Shape::convex_polygon(
            vec![tip, base - vec2(0.0, 5.5), base + vec2(0.0, 5.5)],
            color,
            Stroke::NONE,
        ));
        if moving {
            let point = curve.sample(if forward { phase } else { 1.0 - phase });
            p.circle_filled(point, 8.0, color.gamma_multiply(0.18));
            p.circle_filled(point, 3.5, color);
            ui.ctx().request_repaint_after(Duration::from_millis(60));
        }
    }
    p.add(curve);
    let Some(peer) = local_peer else { return };
    let Some(time) = peer.response else { return };
    let label = format!("{} ms", time.as_millis());
    let center = if start.y == end.y {
        start.lerp(end, 0.5) - vec2(0.0, 17.0)
    } else {
        end - vec2(43.0, (start.y - end.y).signum() * 18.0)
    };
    let tag = p.text(
        center,
        Align2::CENTER_CENTER,
        label,
        theme::mono(12.0),
        theme::MUTED,
    );
    ui.interact(
        tag.expand(4.0),
        ui.scope_id().with(("guard", &peer.device)),
        Sense::hover(),
    )
    .on_hover_text("Time to fetch the last guard snapshot, including address lookup");
}

// Guard faults and participation changes take precedence over job activity.
fn guard_issue(snap: Option<&GuardSnapshot>) -> Option<(&'static str, Color32)> {
    let Some(s) = snap else {
        return Some(("Guard unavailable", theme::FAINT));
    };
    if s.pool_enabled == Some(false) {
        let label = if s.running.is_empty() {
            "Pool off"
        } else {
            "Finishing jobs · Pool off"
        };
        return Some((label, theme::MUTED));
    }
    if s.holding_new_jobs || matches!(s.state, GuardState::Holding | GuardState::Acting) {
        return Some(("Memory hold", theme::RED));
    }
    if s.state == GuardState::Warning {
        return Some(("Memory warning", theme::AMBER));
    }
    None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_switch_only_controls_the_clicked_reporting_peer() {
        let ctx = egui::Context::default();
        let mut view = RendersView::default();
        view.peers.push(Peer {
            device: "worker".into(),
            alias: "studio".into(),
            os: "windows".into(),
            response: None,
            configured: true,
        });
        view.selected_node = Some("local".into());
        view.guards
            .insert("worker".into(), super::super::tests::sample_guard("worker"));
        let pool = PoolControl::default();
        let click = |view: &mut RendersView, pos| {
            let mut change = None;
            for pressed in [None, Some(true), Some(false)] {
                let mut events = vec![egui::Event::PointerMoved(pos)];
                if let Some(pressed) = pressed {
                    events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    });
                }
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            egui::Pos2::ZERO,
                            vec2(708.0, 300.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        change = view.connection_map(ui, "local", &[], &pool);
                    },
                );
                output.textures_delta.clear();
            }
            change
        };
        let switch = pos2(663.0, 50.0);
        assert_eq!(click(&mut view, switch), Some(("worker".into(), false)));
        assert_eq!(view.selected_node.as_deref(), Some("local"));
        view.switches.insert(
            "worker".into(),
            RemoteSwitch {
                target: RemoteSwitchTarget::Enabled(false),
                task: BgTask::default(),
            },
        );
        assert_eq!(click(&mut view, switch), None);
        view.guards.get_mut("worker").unwrap().pool_enabled = Some(false);
        view.confirm_switches();
        assert!(view.switch_errors.is_empty());
        assert_eq!(click(&mut view, switch), Some(("worker".into(), true)));
        assert_eq!(click(&mut view, pos2(500.0, 150.0)), None);
        assert_eq!(view.selected_node.as_deref(), Some("worker"));
        view.guards.clear();
        assert_eq!(click(&mut view, switch), None);
    }

    #[test]
    fn only_live_cross_machine_jobs_draw_arrows() {
        let mut view = RendersView::default();
        for name in ["local-pc", "worker", "laptop"] {
            view.guards
                .insert(name.into(), super::super::tests::sample_guard(name));
            if name != "local-pc" {
                view.peers.push(Peer {
                    device: name.into(),
                    alias: format!("alias-{name}"),
                    os: "linux".into(),
                    response: None,
                    configured: true,
                });
            }
        }
        assert!(view.dispatches("local-pc").is_empty());
        let worker = view.guards.get_mut("worker").unwrap();
        worker.running[0].submitted_by = Some("LOCAL-PC".into());
        worker.waiting[0].submitted_by = Some("local-pc".into());
        assert_eq!(view.dispatches("local-pc"), [(0, 1)].into());
        view.guards.get_mut("local-pc").unwrap().waiting[0].submitted_by =
            Some("alias-worker".into());
        view.guards.get_mut("laptop").unwrap().running[0].submitted_by = Some("worker".into());
        assert_eq!(view.dispatches("local-pc"), [(0, 1), (1, 0), (1, 2)].into());
        for snap in view.guards.values_mut() {
            snap.running.clear();
            snap.waiting.clear();
        }
        assert!(view.dispatches("local-pc").is_empty());
    }

    #[test]
    fn node_summary_counts_jobs_and_prioritizes_guard_warnings() {
        let mut snap = super::super::tests::sample_guard("worker");
        let guards = HashMap::from([("worker".to_owned(), snap.clone())]);
        let empty = JobsReport {
            active: vec![],
            recent: vec![],
        };
        let jobs = merge_pool_jobs(&guards, &empty, &empty, "local");
        let active = jobs.iter().collect::<Vec<_>>();
        assert_eq!(
            Workload::summary(Some(&snap), &active).0,
            "1 running  ·  1 queued"
        );
        assert_eq!(
            Workload::summary(Some(&snap), &active[..1]).0,
            "Running · hero-render"
        );
        snap.holding_new_jobs = true;
        assert_eq!(
            Workload::summary(Some(&snap), &active),
            ("Memory hold".into(), theme::RED)
        );
        assert_eq!(Workload::summary(None, &active).0, "Guard unavailable");
    }
}
