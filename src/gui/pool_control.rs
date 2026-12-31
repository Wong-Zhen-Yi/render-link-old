//! Local compute pool participation controls.
use std::path::PathBuf;
use std::sync::{
    Arc,
    mpsc::{self, RecvTimeoutError},
};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Ui};

use super::tray::{Instance, Waker};
use super::{theme, widgets};
use crate::pool::participation::{self, JobScope, Status};
use crate::pool::workloads::SimpleJobLimits;

const INSTANCE_WATCH_EVERY: Duration = Duration::from_millis(500);
const ACTIVE_STATUS_EVERY: Duration = Duration::from_secs(1);
const IDLE_STATUS_EVERY: Duration = Duration::from_secs(3);
const ERROR_STATUS_EVERY: Duration = Duration::from_secs(5);

struct PoolWorker {
    tx: mpsc::Sender<Action>,
    rx: mpsc::Receiver<Result<Status, String>>,
}

#[derive(Default)]
pub(super) struct PoolControl {
    worker: Option<PoolWorker>,
    status: Option<Status>,
    error: Option<String>,
    saving: bool,
}

#[derive(Clone, Copy)]
enum Action {
    Refresh,
    Set(bool),
    SetScope(JobScope),
    Update,
}

fn run_action(action: Action) -> Result<Status, String> {
    let apply = || -> anyhow::Result<Status> {
        match action {
            Action::Refresh => {}
            Action::Set(enabled) => participation::set(enabled)?,
            Action::SetScope(scope) => participation::set_job_scope(scope)?,
            Action::Update => participation::update_worker()?,
        }
        participation::status()
    };
    apply().map_err(|err| format!("{err:#}"))
}

fn spawn_worker(waker: Arc<Waker>, instance_request: Option<PathBuf>) -> PoolWorker {
    let (tx, rx_cmd) = mpsc::channel::<Action>();
    let (tx_res, rx_res) = mpsc::channel::<Result<Status, String>>();
    std::thread::Builder::new()
        .name("rl-pool-watch".into())
        .spawn(move || {
            // Run the initial status check immediately on startup.
            let initial = run_action(Action::Refresh);
            let mut interval = next_interval(&initial);
            let mut last_check = Instant::now();
            let mut last_sent = Some(initial.clone());
            if tx_res.send(initial).is_err() {
                return;
            }
            waker.wake();

            loop {
                let wait = if instance_request.is_some() {
                    INSTANCE_WATCH_EVERY.min(interval.saturating_sub(last_check.elapsed()))
                } else {
                    interval.saturating_sub(last_check.elapsed())
                };
                match rx_cmd.recv_timeout(wait) {
                    Ok(action) => {
                        let outcome = run_action(action);
                        interval = next_interval(&outcome);
                        last_check = Instant::now();
                        last_sent = Some(outcome.clone());
                        if tx_res.send(outcome).is_err() {
                            return;
                        }
                        waker.wake();
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some(req) = instance_request.as_deref()
                            && Instance::has_signal(req)
                        {
                            waker.wake();
                        }
                        if last_check.elapsed() >= interval {
                            let outcome = run_action(Action::Refresh);
                            interval = next_interval(&outcome);
                            last_check = Instant::now();
                            if last_sent.as_ref() != Some(&outcome) {
                                last_sent = Some(outcome.clone());
                                if tx_res.send(outcome).is_err() {
                                    return;
                                }
                                waker.wake();
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        })
        .expect("spawn pool watcher thread");
    PoolWorker { tx, rx: rx_res }
}

fn next_interval(outcome: &Result<Status, String>) -> Duration {
    match outcome {
        Ok(status) if status.finishing => ACTIVE_STATUS_EVERY,
        Ok(_) => IDLE_STATUS_EVERY,
        Err(_) => ERROR_STATUS_EVERY,
    }
}

impl PoolControl {
    fn ensure_worker(&mut self, waker: &Arc<Waker>, instance_request: Option<PathBuf>) {
        if self.worker.is_none() {
            self.worker = Some(spawn_worker(Arc::clone(waker), instance_request));
        }
    }

    fn start(&mut self, ctx: &egui::Context, action: Action) {
        self.saving = !matches!(action, Action::Refresh);
        if self.worker.is_none() {
            let waker = Arc::new(Waker::default());
            waker.set_ctx(Some(ctx.clone()));
            self.worker = Some(spawn_worker(waker, None));
        }
        if let Some(worker) = &self.worker
            && worker.tx.send(action).is_err()
        {
            self.saving = false;
            self.error = Some("Pool check interrupted".to_owned());
        }
    }

    pub(super) fn poll(&mut self, waker: &Arc<Waker>, instance_request: Option<PathBuf>) {
        self.ensure_worker(waker, instance_request);
        let mut disconnected = false;
        if let Some(worker) = &self.worker {
            loop {
                match worker.rx.try_recv() {
                    Ok(Ok(status)) => {
                        self.status = Some(status);
                        self.error = None;
                        self.saving = false;
                    }
                    Ok(Err(err)) => {
                        self.status = None;
                        self.error = Some(err);
                        self.saving = false;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.worker = None;
            self.status = None;
            self.error = Some("Pool check interrupted".to_owned());
            self.saving = false;
        }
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
        .on_hover_text("Run background jobs here. Switching off lets current jobs finish and blocks queued and new jobs.")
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
