//! Desktop shell. Use the same machine selection for the tree, graph and inspector.
use super::*;
use dashboard::{PAGES, Workload, inactive};

#[derive(Default)]
pub(super) struct Workspace {
    compact: bool,
    hide_details: bool,
    pub inspector: bool,
    search: String,
}

fn area(parent: &mut Ui, rect: Rect) -> Ui {
    let mut ui = parent.new_child(egui::UiBuilder::new().max_rect(rect));
    ui.set_clip_rect(rect.intersect(parent.clip_rect()));
    ui
}

fn page_icon(page: Page) -> Icon {
    match page {
        Page::Connections => Icon::Network,
        Page::Frames => Icon::Frames,
        Page::Timeline => Icon::Timeline,
        Page::Jobs => Icon::Terminal,
        Page::Settings => Icon::Gear,
    }
}

fn panel_button(ui: &mut Ui, left: bool, open: bool, label: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    let p = ui.painter();
    if resp.hovered() || open {
        p.rect_filled(
            rect,
            6,
            if resp.hovered() {
                theme::LINE_STRONG
            } else {
                theme::SELECTED_FILL
            },
        );
    }
    let r = rect.shrink(7.0);
    let stroke = Stroke::new(1.2, theme::TEXT);
    p.rect_stroke(r, 2, stroke, StrokeKind::Inside);
    let x = if left {
        r.left() + 5.0
    } else {
        r.right() - 5.0
    };
    p.vline(x, r.y_range(), stroke);
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(label)
        .clicked()
}

impl Gui {
    pub(super) fn workspace(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        local: &str,
        active: &[&PoolJobItem],
    ) -> (Rect, bool) {
        let view = &mut self.renders;
        let compact = rect.width() < 800.0 || view.workspace.compact;
        let mut rail = rect;
        rail.set_width(if compact {
            52.0
        } else {
            (rect.width() * 0.19).clamp(204.0, 270.0)
        });
        view.sidebar(ui, rail, compact, local, active);

        let mut header = rect;
        header.min.x = rail.right();
        header.set_height(46.0);
        ui.painter().hline(
            header.x_range(),
            header.bottom(),
            Stroke::new(1.0, theme::LINE),
        );
        let mut refresh = false;
        let can_inspect =
            header.width() >= 824.0 && matches!(view.page, Page::Connections | Page::Timeline);
        let mut bar = area(ui, header.shrink2(vec2(12.0, 0.0)));
        bar.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            if rect.width() >= 800.0 && panel_button(ui, true, !compact, "Toggle sidebar") {
                view.workspace.compact = !compact;
            }
            if header.width() > 700.0 {
                ui.weak("Compute pool");
                ui.weak("/");
            }
            let (_, label, _) = PAGES
                .iter()
                .find(|(page, _, _)| *page == view.page)
                .unwrap();
            ui.label(RichText::new(*label).font(theme::semibold(13.0)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if can_inspect
                    && panel_button(
                        ui,
                        false,
                        !view.workspace.hide_details,
                        "Toggle computer details",
                    )
                {
                    view.workspace.hide_details = !view.workspace.hide_details;
                }
                ui.horizontal(|ui| {
                    let mut desktop = self.desktop.borrow_mut();
                    desktop.pool.show(ui, false);
                    let armed = desktop.sleep.is_armed();
                    let sleep_btn = if armed {
                        if header.width() >= 960.0 {
                            Button::new("Cancel sleep")
                                .icon(Icon::Moon)
                                .kind(Kind::Outline)
                                .height(26.0)
                        } else {
                            Button::icon_only(Icon::Moon, "Cancel sleep after renders")
                                .kind(Kind::Outline)
                                .height(26.0)
                        }
                    } else if header.width() >= 1080.0 {
                        Button::new("Sleep after renders")
                            .icon(Icon::Moon)
                            .height(26.0)
                    } else {
                        Button::icon_only(Icon::Moon, "Sleep after renders").height(26.0)
                    };
                    let tip = if armed {
                        desktop
                            .sleep
                            .status_text(Instant::now())
                            .unwrap_or_else(|| "Cancel scheduled sleep".to_owned())
                    } else {
                        "Pause new pool jobs and put this computer to sleep once all local renders finish (30 s countdown).".to_owned()
                    };
                    if ui.add(sleep_btn).on_hover_text(tip).clicked() {
                        let ctx = ui.ctx().clone();
                        let desktop = &mut *desktop;
                        desktop.sleep.toggle(&ctx, &mut desktop.pool);
                    }
                });
                if !matches!(view.page, Page::Settings | Page::Jobs) {
                    refresh = ui
                        .add(Button::icon_only(Icon::Refresh, "Refresh pool"))
                        .clicked();
                    if (view.fast_job.is_running() && view.heard_fast.is_none())
                        || view.remote_job.is_running()
                    {
                        ui.add(Spinner::default());
                    } else if ui.available_width() > 150.0
                        && let Some(time) = view.heard_fast
                    {
                        ui.weak(format!("Updated {}", ago(time.elapsed())));
                    }
                }
            });
        });
        let mut body = Rect::from_min_max(header.left_bottom(), rect.max).shrink2(vec2(18.0, 16.0));
        view.workspace.inspector = can_inspect && !view.workspace.hide_details;
        if view.workspace.inspector {
            let mut right = body;
            right.min.x = right.max.x - (header.width() * 0.24).clamp(222.0, 280.0);
            body.max.x = right.min.x - 18.0;
            view.inspector(
                &mut area(ui, right),
                local,
                active,
                &mut self.desktop.borrow_mut().pool,
                self.rt.handle(),
            );
        }
        (body, refresh)
    }
}

// A fixed, low-contrast patch of starlight behind the app name.
fn sky(p: &egui::Painter, rect: Rect) {
    p.rect_filled(rect, 0, theme::RAIL);
    let mut mesh = egui::Mesh::default();
    for y in 0..=8 {
        for x in 0..=24 {
            let u = x as f32 / 24.0;
            let v = y as f32 / 8.0;
            let light = (-((u - 0.39) * 6.0).powi(2) - ((v - 0.23) * 4.2).powi(2)).exp();
            let color = theme::RAIL
                .lerp_to_gamma(Color32::from_rgb(37, 55, 106), (1.0 - v).powi(2))
                .lerp_to_gamma(Color32::from_rgb(94, 117, 167), light * 0.75);
            mesh.colored_vertex(rect.min + vec2(u * rect.width(), v * 86.0), color);
            if x > 0 && y > 0 {
                let i = y * 25 + x;
                mesh.add_triangle(i - 26, i - 25, i);
                mesh.add_triangle(i - 26, i, i - 1);
            }
        }
    }
    p.add(mesh);
    for i in 1..74 {
        let pos = rect.min
            + vec2(
                ((i * 71) % 101) as f32 / 101.0 * rect.width(),
                ((i * i * 7) % 59) as f32,
            );
        p.circle_filled(
            pos,
            0.45 + (i % 4) as f32 * 0.11,
            Color32::from_white_alpha(38 + (i * 19 % 83) as u8),
        );
    }
}

fn nav(ui: &mut Ui, page: Page, label: &str, selected: bool, compact: bool, badge: usize) -> bool {
    let (rect, resp) = widgets::row(ui, 32.0, Sense::click());
    let painter = ui.painter();
    let color = if selected { theme::TEXT } else { theme::MUTED };
    if selected || resp.hovered() || resp.has_focus() {
        painter.rect_filled(
            rect,
            6,
            if selected {
                theme::SELECTED_FILL
            } else {
                theme::HOVER
            },
        );
    }
    let center = rect.left_center() + vec2(18.0, 0.0);
    widgets::paint_icon(
        painter,
        Rect::from_center_size(center, vec2(16.0, 16.0)),
        page_icon(page),
        if selected { theme::ACCENT } else { color },
    );
    if !compact {
        painter.text(
            center + vec2(17.0, 0.0),
            Align2::LEFT_CENTER,
            label,
            if selected {
                theme::semibold(12.5)
            } else {
                theme::regular(12.5)
            },
            color,
        );
        if badge > 0 {
            painter.text(
                rect.right_center() - vec2(12.0, 0.0),
                Align2::RIGHT_CENTER,
                badge,
                theme::regular(12.0),
                theme::ACCENT,
            );
        }
    }
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(label)
        .clicked()
}

impl RendersView {
    fn sidebar(
        &mut self,
        parent: &mut Ui,
        rect: Rect,
        compact: bool,
        local: &str,
        active: &[&PoolJobItem],
    ) {
        sky(&parent.painter_at(rect), rect);
        let mut ui = area(parent, rect.shrink(8.0));
        ui.spacing_mut().item_spacing.y = 3.0;
        let (logo, _) = widgets::row(&mut ui, 32.0, Sense::hover());
        let center = logo.left_center() + vec2(18.0, 0.0);
        let painter = ui.painter();
        for offset in [4.5, 0.0, -4.5] {
            let pt = center + vec2(0.0, offset);
            painter.add(egui::Shape::convex_polygon(
                vec![
                    pt - vec2(9.0, 0.0),
                    pt - vec2(0.0, 4.5),
                    pt + vec2(9.0, 0.0),
                    pt + vec2(0.0, 4.5),
                ],
                theme::RAIL,
                Stroke::new(1.5, Color32::from_rgb(70, 217, 239)),
            ));
        }
        if !compact {
            painter.text(
                center + vec2(18.0, 0.0),
                Align2::LEFT_CENTER,
                "Render Link",
                theme::semibold(14.5),
                theme::TEXT,
            );
        }
        ui.add_space(11.0);
        for &(page, label, _) in &PAGES[..4] {
            let badge = if page == Page::Jobs { active.len() } else { 0 };
            if nav(&mut ui, page, label, page == self.page, compact, badge) {
                self.page = page;
            }
        }
        let mut foot = ui.available_rect_before_wrap();
        foot.min.y = foot.max.y - 32.0;
        if nav(
            &mut area(&mut ui, foot),
            Page::Settings,
            "Settings",
            self.page == Page::Settings,
            compact,
            0,
        ) {
            self.page = Page::Settings;
        }
        if compact {
            return;
        }
        ui.add_space(14.0);
        ui.separator();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            widgets::icon(ui, Icon::Search, 15.0, theme::FAINT);
            ui.add(
                egui::TextEdit::singleline(&mut self.workspace.search)
                    .hint_text("Search computers")
                    .frame(egui::Frame::NONE)
                    .desired_width(ui.available_width()),
            );
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_space(5.0);
            ui.label(
                RichText::new("Computers")
                    .font(theme::semibold(12.0))
                    .color(theme::MUTED),
            );
            ui.weak(format!("{}/{}", self.guards.len(), self.peers.len() + 1));
        });
        let query = self.workspace.search.trim().to_lowercase();
        let mut list = ui.available_rect_before_wrap();
        list.max.y = foot.top() - 10.0;
        egui::ScrollArea::vertical()
            .id_salt("computers")
            .show(&mut area(&mut ui, list), |ui| {
                let mut count = 0;
                for (name, alias, os) in std::iter::once((local, "", std::env::consts::OS)).chain(
                    self.peers
                        .iter()
                        .map(|peer| (peer.device.as_str(), peer.alias.as_str(), peer.os.as_str())),
                ) {
                    if ![name, alias, os]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&query))
                    {
                        continue;
                    }
                    count += 1;
                    let (r, resp) = widgets::row(ui, 46.0, Sense::click());
                    let selected = self.selected_node.as_deref().unwrap_or(local) == name
                        && self.page == Page::Connections;
                    let mut p = ui.painter_at(r);
                    let snap = self.guards.get(name);
                    let dimmed = self.heard_fast.is_some() && inactive(snap);
                    if selected || resp.hovered() || dimmed {
                        p.rect_filled(
                            r,
                            6,
                            if dimmed && !resp.hovered() && !selected {
                                theme::PANEL
                            } else if selected {
                                theme::SELECTED_FILL
                            } else {
                                theme::HOVER
                            },
                        );
                    }
                    if dimmed {
                        p.multiply_opacity(0.7);
                    }
                    let center = r.left_center() + vec2(18.0, -8.0);
                    widgets::paint_icon(
                        &p,
                        Rect::from_center_size(center, vec2(15.0, 15.0)),
                        Icon::Monitor,
                        self.computer_color(name, local),
                    );
                    widgets::text(
                        &p,
                        center + vec2(16.0, 0.0),
                        Align2::LEFT_CENTER,
                        name,
                        theme::semibold(12.0),
                        theme::TEXT,
                        r.width() - 58.0,
                    );
                    let jobs = self.jobs_on_node(active, name);
                    let (label, color) = Workload::summary(snap, &jobs);
                    p.circle_filled(r.right_top() + vec2(-12.0, 15.0), 3.3, color);
                    let details = if jobs.is_empty() {
                        format!("{} · {label}", if name == local { "Local" } else { os })
                    } else {
                        label.clone()
                    };
                    widgets::text(
                        &p,
                        center + vec2(16.0, 18.0),
                        Align2::LEFT_CENTER,
                        details,
                        theme::regular(11.0),
                        theme::MUTED,
                        r.width() - 42.0,
                    );
                    if resp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(format!("{name} · {label}"))
                        .clicked()
                    {
                        self.page = Page::Connections;
                        self.selected_node = Some(name.to_owned());
                    }
                }
                if count == 0 {
                    ui.weak("No matching computers");
                }
            });
    }

    fn inspector(
        &mut self,
        ui: &mut Ui,
        local: &str,
        active: &[&PoolJobItem],
        pool: &mut crate::gui::pool_control::PoolControl,
        rt: &tokio::runtime::Handle,
    ) {
        let name = self.selected_node.as_deref().unwrap_or(local).to_owned();
        let snap = self.guards.get(&name).cloned();
        let jobs = self.jobs_on_node(active, &name);
        let work = Workload::new(&jobs);
        let (label, color) = work.status(snap.as_ref());
        let Workload {
            running,
            waiting,
            paused,
        } = work;
        let frame = egui::Frame::NONE
            .fill(if inactive(snap.as_ref()) {
                theme::BG
            } else {
                Color32::from_rgb(56, 66, 79)
            })
            .stroke(Stroke::new(1.0, Color32::from_rgb(69, 81, 94)))
            .corner_radius(12)
            .inner_margin(14);
        let mut scope_change = None;
        egui::ScrollArea::vertical().id_salt("details").show(ui, |ui| {
            frame.show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().interact_size.y = 20.0;
                ui.horizontal(|ui| {
                    widgets::icon(ui, Icon::Monitor, 16.0, self.computer_color(&name, local));
                    let title = RichText::new(&name).font(theme::semibold(12.5));
                    ui.add(egui::Label::new(title).truncate()).on_hover_text(&name);
                });
                ui.horizontal(|ui| {
                    widgets::dot(ui, color);
                    ui.colored_label(color, label);
                });
                ui.separator();
                let Some(s) = snap.as_ref() else {
                    ui.weak("Recent jobs may be out of date. Check the load guard on this computer.");
                    return;
                };
                let is_local = name == local;
                let peer = self.peers.iter().find(|p| p.device == name);
                let is_configured = is_local || peer.is_some_and(|p| p.configured);
                if is_local {
                    ui.weak("This computer");
                } else if !is_configured {
                    ui.weak("Discovered on Tailscale · View-only");
                }
                metric(ui, "System", &s.os);
                if let Some(usage) = s.cpu_percent.filter(|&v| v <= 100) {
                    metric(ui, "CPU usage", &format!("{usage}%"));
                }
                if s.cpu_count > 0 { metric(ui, "CPU threads", &s.cpu_count.to_string()); }
                if let Some(time) = peer.and_then(|p| p.response) {
                    metric(ui, "Response", &format!("{} ms", time.as_millis()));
                }
                let current_scope = if is_local {
                    pool.job_scope().or(s.job_scope)
                } else {
                    s.job_scope
                };
                if let Some(scope) = current_scope {
                    ui.separator();
                    ui.strong("Job scope");
                    if is_configured {
                        let saving = if is_local {
                            pool.saving()
                        } else {
                            self.switches.contains_key(&name)
                        };
                        let mut simple_only = scope.is_simple_only();
                        if ui
                            .add_enabled(
                                !saving,
                                widgets::switch(&mut simple_only, "Simple jobs only"),
                            )
                            .on_hover_text(format!(
                                "Restrict {} to simple jobs ({}).",
                                name,
                                crate::pool::workloads::SimpleJobLimits::SUMMARY
                            ))
                            .changed()
                        {
                            scope_change = Some(if simple_only {
                                crate::pool::participation::JobScope::SimpleOnly
                            } else {
                                crate::pool::participation::JobScope::All
                            });
                        }
                    } else {
                        metric(
                            ui,
                            "Accepted",
                            if scope.is_simple_only() {
                                "Simple jobs only"
                            } else {
                                "All jobs"
                            },
                        );
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(crate::pool::workloads::SimpleJobLimits::SUMMARY)
                                .small()
                                .color(theme::MUTED),
                        )
                        .wrap(),
                    );
                }
                ui.separator();
                ui.strong("Memory");
                memory(ui, "RAM", s.ram_total_mib, s.ram_free_mib);
                if let Some(ram) = s.effective_ram_free_mib {
                    metric(ui, "Available", &format_mib(ram));
                }
                if let Some(gpu) = &s.gpu_name { ui.weak(gpu); }
                if s.vram_total_mib.is_some() {
                    memory(ui, "VRAM", s.vram_total_mib, s.vram_free_mib);
                    if let Some(vram) = s.vram_free_mib { metric(ui, "VRAM free", &format_mib(vram)); }
                } else if s.os == "macos" && s.gpu_name.is_some() {
                    metric(ui, "GPU memory", "Unified");
                }
                ui.separator();
                ui.strong("Work on this computer");
                metric(ui, "Running", &running.to_string());
                metric(ui, "Waiting", &waiting.to_string());
                if paused > 0 { metric(ui, "Paused", &paused.to_string()); }
                for job in jobs {
                    ui.add(egui::Label::new(&job.label).truncate()).on_hover_text(&job.label);
                    ui.weak(format!("{} · {}", job.status, job_timing_text(job, now_ms())));
                }
                if let Some(reason) = s.waiting.first().map(|j| j.reason.as_str()).or(s.last_action.as_deref()) {
                    ui.separator();
                    ui.colored_label(theme::AMBER, reason);
                }
            });
        });
        if let Some(new_scope) = scope_change {
            if name == local {
                pool.set_job_scope(ui.ctx(), new_scope);
            } else {
                self.switch_errors.remove(&name);
                let device = name.clone();
                let task = BgTask::spawn(rt, ui.ctx(), async move {
                    crate::pool::participation::set_remote_scope(&device, new_scope).await
                });
                self.switches.insert(
                    name,
                    dashboard::RemoteSwitch {
                        target: dashboard::RemoteSwitchTarget::Scope(new_scope),
                        task,
                    },
                );
            }
        }
    }
}

fn metric(ui: &mut Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.weak(label);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value).font(theme::semibold(11.5)));
        });
    });
}

fn memory(ui: &mut Ui, label: &str, total: Option<u64>, free: Option<u64>) {
    if let (Some(total), Some(free)) = (total, free)
        && total > 0
    {
        let used = total.saturating_sub(free);
        metric(
            ui,
            label,
            &format!("{} / {}", format_mib(used), format_mib(total)),
        );
        let (mut bar, _) = widgets::row(ui, 4.0, Sense::hover());
        ui.painter().rect_filled(bar, 2, theme::LINE_STRONG);
        bar.set_width(bar.width() * used as f32 / total as f32);
        ui.painter().rect_filled(bar, 2, theme::ACCENT);
    }
}
