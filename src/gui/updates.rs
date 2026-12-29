//! The tray lives longer than any monitor window, including its egui storage.
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use eframe::egui::{Context as EguiContext, Ui};
use serde::{Deserialize, Serialize};

use super::{
    task::{BgTask, PollState},
    theme, widgets,
};
use crate::update::{self, Check, Staged, Update};

const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const RETRY: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Preferences {
    check: bool,
    install: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            check: !cfg!(debug_assertions),
            install: false,
        }
    }
}

fn settings_path() -> Result<PathBuf> {
    Ok(crate::pool::home_dir()
        .context("Missing home directory")?
        .join(".config/render-link/updates.json"))
}

impl Preferences {
    fn read() -> Result<Self> {
        match fs::read(settings_path()?) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save(self) -> Result<()> {
        crate::util::atomic_write(&settings_path()?, |f| Ok(serde_json::to_writer(f, &self)?))
    }
}

enum Step {
    Checked(Check),
    Prepared(Staged, bool),
}

#[derive(Default)]
pub(super) struct Updates {
    prefs: Preferences,
    installation: Option<(update::InstalledUpdate, Instant)>,
    task: BgTask<Result<Step>>,
    available: Option<Update>,
    waiting: Option<Staged>,
    next: Option<Instant>,
    status: String,
    error: Option<String>,
    pub restart: Option<(PathBuf, bool)>,
}

impl Updates {
    pub fn load(skip_checks: bool) -> Self {
        let mut state = Self {
            installation: update::InstalledUpdate::new()
                .ok()
                .map(|watch| (watch, Instant::now())),
            ..Self::default()
        };
        match Preferences::read() {
            Ok(prefs) => state.prefs = prefs,
            Err(e) => {
                state.prefs.check = false;
                state.error = Some(format!("Could not load update preferences. {e:#}"));
            }
        }
        if skip_checks {
            state.next = Some(Instant::now() + INTERVAL);
        }
        state
    }

    fn check(&mut self, ctx: &EguiContext) {
        self.error = None;
        self.available = None;
        self.status = "Checking GitHub Releases…".into();
        self.next = Some(Instant::now() + INTERVAL);
        self.task = BgTask::spawn_thread(ctx, || update::check().map(Step::Checked));
    }

    fn install(&mut self, ctx: &EguiContext, update: Update) {
        self.error = None;
        self.status = format!("Downloading and verifying v{}…", update.version());
        self.task = BgTask::spawn_thread(ctx, move || {
            let staged = update.download()?;
            let ready = staged.prepare()?;
            Ok(Step::Prepared(staged, ready))
        });
    }

    fn finish(&mut self, ctx: &EguiContext, visible: bool, step: Step) -> Result<()> {
        match step {
            Step::Checked(Check::NoReleases) => {
                self.status = "No stable releases published yet.".into()
            }
            Step::Checked(Check::Current) => self.status = "Render Link is up to date.".into(),
            Step::Checked(Check::Available(update)) => {
                if self.prefs.check && self.prefs.install {
                    self.install(ctx, update);
                } else {
                    self.status = format!("Signed update v{} available.", update.version());
                    self.available = Some(update);
                }
            }
            Step::Prepared(staged, ready) => {
                if ready && let Some(gate) = crate::pool::participation::idle_gate()? {
                    self.restart = Some((staged.commit(gate)?, visible));
                } else {
                    self.status = "Update verified. Waiting for local jobs to finish…".into();
                    self.waiting = Some(staged);
                    self.next = Some(Instant::now() + RETRY);
                }
            }
        }
        Ok(())
    }

    pub fn poll(&mut self, ctx: &EguiContext, visible: bool) {
        if let Some((watch, last)) = &mut self.installation
            && last.elapsed() >= Duration::from_secs(5)
        {
            *last = Instant::now();
            if let Ok(Some(_gate)) = watch.ready() {
                self.restart = Some((watch.exe.clone(), visible));
                return;
            }
        }
        let result = match self.task.poll_state() {
            PollState::Ready(r) => r.and_then(|step| self.finish(ctx, visible, step)),
            PollState::Closed => Err(anyhow::anyhow!("Update check interrupted")),
            PollState::Pending => Ok(()),
        };
        if let Err(e) = result {
            self.error = Some(format!("{e:#}"));
            self.status.clear();
            self.next = Some(Instant::now() + INTERVAL);
        }
        if self.task.is_running()
            || self.restart.is_some()
            || self.next.is_some_and(|t| t > Instant::now())
        {
            return;
        }
        if let Some(staged) = self.waiting.take() {
            self.task = BgTask::spawn_thread(ctx, move || {
                let ready = staged.prepare()?;
                Ok(Step::Prepared(staged, ready))
            });
        } else if self.prefs.check {
            self.check(ctx);
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.heading("Software updates");
            ui.weak(format!("Render Link v{}", update::VERSION));
        });
        let mut prefs = self.prefs;
        ui.add(widgets::switch(
            &mut prefs.check,
            "Check on startup and every 6 hours",
        ));
        if !prefs.check {
            prefs.install = false;
        }
        ui.add_enabled(
            prefs.check,
            widgets::switch(
                &mut prefs.install,
                "Install automatically when this computer is idle",
            ),
        );
        if prefs != self.prefs {
            match prefs.save() {
                Ok(()) => {
                    if !prefs.check || (self.prefs.install && !prefs.install) {
                        self.cancel();
                    } else {
                        self.next = None;
                    }
                    self.prefs = prefs;
                    self.error = None;
                }
                Err(e) => self.error = Some(format!("Could not save update preferences. {e:#}")),
            }
        }
        ui.weak("Signed updates restart the desktop and load guard after local jobs finish.");
        ui.horizontal_wrapped(|ui| {
            if self.waiting.is_some() || self.task.is_running() {
                if self.task.is_running() {
                    ui.spinner();
                }
                if ui.button("Cancel").clicked() {
                    self.cancel();
                }
            } else {
                if ui.button("Check for updates").clicked() {
                    self.check(ui.ctx());
                }
                if self.available.is_some()
                    && ui.button("Install when idle").clicked()
                    && let Some(update) = self.available.take()
                {
                    self.install(ui.ctx(), update);
                }
            }
            if let Some(message) = &self.error {
                ui.colored_label(theme::RED, message);
            } else {
                ui.label(&self.status);
            }
        });
    }

    fn cancel(&mut self) {
        self.task.clear();
        self.waiting = None;
        self.status.clear();
        self.next = Some(Instant::now() + INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_check_cannot_install_or_immediately_restart() {
        let ctx = EguiContext::default();
        let mut updates = Updates {
            prefs: Preferences {
                check: true,
                install: true,
            },
            task: BgTask::spawn_thread(&ctx, || Ok(Step::Checked(Check::Current))),
            ..Default::default()
        };
        updates.cancel();
        updates.poll(&ctx, false);
        assert!(!updates.task.is_running());
        assert!(updates.status.is_empty());
        assert!(updates.restart.is_none());
    }

    #[test]
    fn disabled_checks_stay_off_in_the_tray_and_window() {
        let ctx = EguiContext::default();
        let mut updates = Updates::default();
        updates.prefs.check = false;
        updates.poll(&ctx, false);
        assert!(!updates.task.is_running());
        updates.poll(&ctx, true);
        assert!(!updates.task.is_running());
    }
}
