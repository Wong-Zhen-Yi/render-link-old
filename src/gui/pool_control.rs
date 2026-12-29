//! The local switch is independent of hosting and remote device surveys.
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};

use super::task::{BgTask, PollState};
use super::{theme, widgets};
use crate::pool::participation::{self, JobScope, Status};
use crate::pool::workloads::SimpleJobLimits;

#[derive(Default)]
pub(super) struct PoolControl {
    task: BgTask<anyhow::Result<Status>>,
    status: Option<Status>,
    error: Option<String>,
    refreshed: Option<Instant>,
    saving: bool,
}

#[derive(Clone, Copy)]
enum Action {
    Refresh,
    Set(bool),
    SetScope(JobScope),
    Update,
}

impl PoolControl {
    fn start(&mut self, ctx: &egui::Context, action: Action) {
        self.saving = !matches!(action, Action::Refresh);
        self.task = BgTask::spawn_thread(ctx, move || {
            match action {
                Action::Refresh => {}
                Action::Set(enabled) => participation::set(enabled)?,
                Action::SetScope(scope) => participation::set_job_scope(scope)?,
                Action::Update => participation::update_worker()?,
            }
            participation::status()
        });
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        let result = match self.task.poll_state() {
            PollState::Ready(result) => Some(result),
            PollState::Closed => Some(Err(anyhow::anyhow!("Pool check interrupted"))),
            PollState::Pending => None,
        };
        if let Some(result) = result {
            self.refreshed = Some(Instant::now());
            match result {
                Ok(status) => {
                    self.status = Some(status);
                    self.error = None;
                }
                Err(err) => {
                    self.status = None;
                    self.error = Some(format!("{err:#}"));
                }
            }
            self.saving = false;
        }
        let interval = Duration::from_secs(if self.error.is_some() { 5 } else { 1 });
        if !self.task.is_running() && self.refreshed.is_none_or(|t| t.elapsed() >= interval) {
            self.start(ctx, Action::Refresh);
        }
        ctx.request_repaint_after(interval);
    }

    pub(super) fn tray_state(&self) -> super::tray::MenuState {
        super::tray::MenuState::new(self.status.as_ref(), self.saving, self.error.is_some())
    }

    pub(super) fn enabled(&self) -> Option<bool> {
        self.status.as_ref().map(|s| s.enabled)
    }

    pub(super) fn job_scope(&self) -> Option<JobScope> {
        self.status.as_ref().map(|s| s.job_scope)
    }

    pub(super) fn saving(&self) -> bool {
        self.saving
    }

    pub(super) fn set_enabled(&mut self, ctx: &egui::Context, enabled: bool) {
        if !self.saving && self.status.as_ref().is_some_and(|s| s.enabled != enabled) {
            self.start(ctx, Action::Set(enabled));
        }
    }

    pub(super) fn set_job_scope(&mut self, ctx: &egui::Context, scope: JobScope) {
        if !self.saving && self.status.as_ref().is_some_and(|s| s.job_scope != scope) {
            self.start(ctx, Action::SetScope(scope));
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, transferring: bool) {
        if let Some(error) = &self.error {
            ui.colored_label(theme::RED, error);
        }
        let Some(status) = &self.status else {
            ui.label("Checking compute pool…");
            return;
        };
        if let Some(action) = controls(ui, status, self.saving, transferring) {
            self.start(ui.ctx(), action);
        }
    }
}

fn controls(ui: &mut Ui, status: &Status, saving: bool, transferring: bool) -> Option<Action> {
    let mut enabled = status.enabled;
    let switch = widgets::switch(&mut enabled, "This computer");
    let changed = ui.add_enabled(!saving, switch)
        .on_hover_text("Run background jobs here. Switching off lets current jobs finish and blocks queued and new jobs. Hosting stays unchanged.")
        .changed();
    let mut simple_only = status.job_scope.is_simple_only();
    let scope_changed = ui
        .add_enabled(!saving, widgets::switch(&mut simple_only, "Simple only"))
        .on_hover_text(format!(
            "Only accept simple jobs on this computer ({}). Allows test, compute, encode, bob, mesh, motion, audio, and build; blocks heavy Blender renders, bakes, rigs, LLM, voice, and Unreal.",
            SimpleJobLimits::SUMMARY
        ))
        .changed();
    let note = |ui: &mut Ui, text: &str, color| {
        ui.add(egui::Label::new(RichText::new(text).small().color(color)).wrap());
    };
    if saving || changed || scope_changed {
        note(ui, "Updating compute pool…", theme::MUTED);
        if changed {
            return Some(Action::Set(enabled));
        }
        if scope_changed {
            return Some(Action::SetScope(if simple_only {
                JobScope::SimpleOnly
            } else {
                JobScope::All
            }));
        }
        return None;
    }
    if status.finishing {
        note(
            ui,
            if enabled {
                "Running pool work"
            } else {
                "Finishing pool work. Leave this computer open."
            },
            theme::AMBER,
        );
    }
    if status.worker_update_required {
        note(
            ui,
            "Older workers may still accept jobs or stall the queue. Update when idle.",
            theme::AMBER,
        );
        if ui.add_enabled(!status.finishing, widgets::Button::new("Update pool worker"))
            .on_hover_text("Back up the installed Python worker and replace it with the version bundled with Render Link.")
            .clicked() {
            return Some(Action::Update);
        }
    } else if !enabled && !status.finishing {
        if transferring {
            note(ui, "Out of pool. Transfer in progress.", theme::AMBER);
        } else {
            note(ui, "Out of pool. Safe to pack up.", theme::GREEN);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_drains_without_offering_to_cancel_or_showing_ready_early() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut status = Status {
            enabled: true,
            job_scope: JobScope::All,
            simple_limits: SimpleJobLimits::DEFAULT,
            finishing: true,
            worker_update_required: false,
        };
        let frame = |status: &Status, pressed: Option<bool>, transferring: bool| {
            let mut action = None;
            let pos = egui::pos2(14.0, 12.0);
            let events = pressed.map_or_else(Vec::new, |pressed| {
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]
            });
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(196.0, 160.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    action = controls(ui, status, false, transferring);
                    assert!(ui.min_rect().right() <= 197.0);
                },
            );
            output.textures_delta.clear();
            let labels = output
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) => Some(t.galley.job.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ");
            (action, labels)
        };
        frame(&status, None, false);
        frame(&status, Some(true), false);
        assert!(matches!(
            frame(&status, Some(false), false).0,
            Some(Action::Set(false))
        ));
        status.enabled = false;
        let draining = frame(&status, None, false).1;
        assert!(draining.contains("Finishing") && !draining.contains("Safe"));
        status.finishing = false;
        assert!(!frame(&status, None, true).1.contains("Safe"));
        assert!(frame(&status, None, false).1.contains("Safe"));
        status.worker_update_required = true;
        assert!(!frame(&status, None, false).1.contains("Safe"));
    }
}
