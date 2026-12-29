//! Sleep this computer once all local renders and pool jobs finish.
//! Lives on `Desktop` so arming sleep continues working even when minimized or
//! closed to the system tray.

use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui;

use super::pool_control::PoolControl;
use super::task::{BgTask, PollState};

const CHECK_INTERVAL: Duration = Duration::from_secs(2);
const COUNTDOWN_DURATION: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SleepPhase {
    Off,
    Waiting { active_jobs: usize },
    Countdown { until: Instant },
    Suspending,
}

pub(super) struct SleepAfterRenders {
    phase: SleepPhase,
    check_task: BgTask<usize>,
    suspend_task: BgTask<Result<()>>,
    last_check: Option<Instant>,
    error: Option<String>,
}

impl Default for SleepAfterRenders {
    fn default() -> Self {
        Self {
            phase: SleepPhase::Off,
            check_task: BgTask::default(),
            suspend_task: BgTask::default(),
            last_check: None,
            error: None,
        }
    }
}

impl SleepAfterRenders {
    pub(super) fn is_armed(&self) -> bool {
        !matches!(self.phase, SleepPhase::Off)
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn clear_error(&mut self) {
        self.error = None;
    }

    pub(super) fn status_text(&self, now: Instant) -> Option<String> {
        match self.phase {
            SleepPhase::Off => None,
            SleepPhase::Waiting { active_jobs: 0 } => {
                Some("Checking local renders before sleeping…".to_owned())
            }
            SleepPhase::Waiting { active_jobs: 1 } => {
                Some("Will sleep after 1 active render finishes".to_owned())
            }
            SleepPhase::Waiting { active_jobs } => Some(format!(
                "Will sleep after {active_jobs} active renders finish"
            )),
            SleepPhase::Countdown { until } => {
                let secs = until.saturating_duration_since(now).as_secs().max(1);
                Some(format!("All renders done · Sleeping in {secs} s"))
            }
            SleepPhase::Suspending => Some("Putting this computer to sleep…".to_owned()),
        }
    }

    pub(super) fn tray_status(&self, now: Instant) -> Option<&'static str> {
        match self.phase {
            SleepPhase::Off => None,
            SleepPhase::Waiting { .. } => Some("Will sleep after renders"),
            SleepPhase::Countdown { until } => {
                let _ = until.saturating_duration_since(now);
                Some("All renders done · Sleeping soon")
            }
            SleepPhase::Suspending => Some("Putting computer to sleep…"),
        }
    }

    pub(super) fn arm(&mut self, ctx: &egui::Context, pool: &mut PoolControl) {
        self.error = None;
        self.phase = SleepPhase::Waiting { active_jobs: 0 };
        self.last_check = None;
        // Stop accepting new pool jobs so the local queue can actually drain.
        pool.set_enabled(ctx, false);
        self.start_check(ctx);
    }

    pub(super) fn cancel(&mut self) {
        self.phase = SleepPhase::Off;
        self.check_task.clear();
        self.last_check = None;
        self.error = None;
    }

    pub(super) fn toggle(&mut self, ctx: &egui::Context, pool: &mut PoolControl) {
        if self.is_armed() {
            self.cancel();
        } else {
            self.arm(ctx, pool);
        }
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context, pool: &mut PoolControl) {
        if let PollState::Ready(res) = self.suspend_task.poll_state() {
            self.phase = SleepPhase::Off;
            self.last_check = None;
            if let Err(err) = res {
                self.error = Some(format!("Could not put this computer to sleep: {err:#}"));
            }
        }

        if matches!(self.phase, SleepPhase::Off | SleepPhase::Suspending) {
            return;
        }

        // If participation finished turning on again or wasn't yet fetched when armed,
        // ensure local intake stays off while armed.
        if pool.enabled() == Some(true) && !pool.saving() {
            pool.set_enabled(ctx, false);
        }

        let now = Instant::now();
        if let PollState::Ready(busy_count) = self.check_task.poll_state() {
            self.last_check = Some(now);
            if self.advance(now, busy_count) {
                self.trigger_suspend(ctx);
                return;
            }
        } else if matches!(self.phase, SleepPhase::Countdown { until } if now >= until)
            && !self.check_task.is_running()
        {
            // Run one final synchronous-equivalent background check right at deadline
            // before actually suspending so we never sleep if a job just started.
            self.start_check(ctx);
        }

        if !self.check_task.is_running()
            && self
                .last_check
                .is_none_or(|at| at.elapsed() >= CHECK_INTERVAL)
        {
            self.start_check(ctx);
        }

        let wake = match self.phase {
            SleepPhase::Countdown { .. } => Duration::from_secs(1),
            SleepPhase::Waiting { .. } => CHECK_INTERVAL,
            SleepPhase::Off | SleepPhase::Suspending => return,
        };
        ctx.request_repaint_after(wake);
    }

    fn start_check(&mut self, ctx: &egui::Context) {
        self.check_task = BgTask::spawn_thread(ctx, local_active_render_count);
    }

    fn trigger_suspend(&mut self, ctx: &egui::Context) {
        self.phase = SleepPhase::Suspending;
        self.check_task.clear();
        self.suspend_task = BgTask::spawn_thread(ctx, crate::util::suspend_computer);
    }

    /// Advances the sleep state machine using a fresh `busy_count`.
    /// Returns `true` when the grace countdown has elapsed while continuously
    /// idle and OS suspend should fire.
    fn advance(&mut self, now: Instant, busy_count: usize) -> bool {
        match self.phase {
            SleepPhase::Off | SleepPhase::Suspending => false,
            SleepPhase::Waiting { .. } => {
                if busy_count > 0 {
                    self.phase = SleepPhase::Waiting {
                        active_jobs: busy_count,
                    };
                } else {
                    self.phase = SleepPhase::Countdown {
                        until: now + COUNTDOWN_DURATION,
                    };
                }
                false
            }
            SleepPhase::Countdown { until } => {
                if busy_count > 0 {
                    self.phase = SleepPhase::Waiting {
                        active_jobs: busy_count,
                    };
                    false
                } else {
                    now >= until
                }
            }
        }
    }
}

/// Counts active/queued local pool jobs plus detected local heavy render/encode
/// processes so this computer never sleeps mid-render.
fn local_active_render_count() -> usize {
    let snap = crate::pool::guard::local_snapshot();
    let count = snap.running.len() + snap.waiting.len() + snap.external_heavy.len();
    if count > 0 {
        return count;
    }
    let finishing = crate::pool::participation::status()
        .map(|s| s.finishing)
        .unwrap_or(false);
    if finishing || crate::pool::jobs::has_live_local_jobs() {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_waits_for_active_jobs_counts_down_resets_if_busy_and_fires_once() {
        let mut sleep = SleepAfterRenders::default();
        let t0 = Instant::now();
        assert!(!sleep.is_armed());

        sleep.phase = SleepPhase::Waiting { active_jobs: 0 };
        assert!(sleep.is_armed());

        // Still running 2 jobs -> stays in Waiting.
        assert!(!sleep.advance(t0, 2));
        assert_eq!(sleep.phase, SleepPhase::Waiting { active_jobs: 2 });
        assert_eq!(
            sleep.status_text(t0).as_deref(),
            Some("Will sleep after 2 active renders finish")
        );

        // Jobs finish -> enters countdown.
        let t1 = t0 + Duration::from_secs(5);
        assert!(!sleep.advance(t1, 0));
        assert_eq!(
            sleep.phase,
            SleepPhase::Countdown {
                until: t1 + COUNTDOWN_DURATION
            }
        );

        // Halfway through countdown, still idle -> does not fire yet.
        let t2 = t1 + Duration::from_secs(10);
        assert!(!sleep.advance(t2, 0));
        assert!(sleep.status_text(t2).unwrap().contains("Sleeping in 20 s"));

        // A new render starts during countdown -> resets back to Waiting!
        let t3 = t2 + Duration::from_secs(2);
        assert!(!sleep.advance(t3, 1));
        assert_eq!(sleep.phase, SleepPhase::Waiting { active_jobs: 1 });

        // Idle again -> starts a fresh countdown.
        let t4 = t3 + Duration::from_secs(5);
        assert!(!sleep.advance(t4, 0));
        let deadline = t4 + COUNTDOWN_DURATION;
        assert!(!sleep.advance(deadline - Duration::from_secs(1), 0));
        assert!(sleep.advance(deadline, 0));

        // Canceling returns cleanly to Off.
        sleep.cancel();
        assert!(!sleep.is_armed());
        assert_eq!(sleep.phase, SleepPhase::Off);
    }
}
