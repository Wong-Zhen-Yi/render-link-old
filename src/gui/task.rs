#![allow(dead_code)]

//! Shared one-shot background task runner for launcher UI modules.
//!
//! Replaces repeated `oneshot::channel` + `rt.spawn` + `ctx.request_repaint()`
//! + `try_recv()` boilerplate across `gui.rs` and its submodules.

use std::future::Future;

use eframe::egui;
use tokio::sync::oneshot::{self, error::TryRecvError};

/// Outcome of polling an active [`BgTask`].
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PollState<T> {
    Pending,
    Ready(T),
    Closed,
}

/// A single in-flight background computation whose completion wakes egui.
pub(super) struct BgTask<T> {
    rx: Option<oneshot::Receiver<T>>,
}

impl<T> Default for BgTask<T> {
    fn default() -> Self {
        Self { rx: None }
    }
}

impl<T: Send + 'static> BgTask<T> {
    /// Spawns an async task on `rt` and requests a repaint when it finishes.
    pub(super) fn spawn<F>(rt: &tokio::runtime::Handle, ctx: &egui::Context, fut: F) -> Self
    where
        F: Future<Output = T> + Send + 'static,
    {
        Self::spawn_if(rt, ctx, fut, |_| true)
    }

    /// Spawns an async task on `rt` and requests a repaint only when `changed`
    /// returns `true`, preventing idle background polls from repainting static UI.
    pub(super) fn spawn_if<F, P>(
        rt: &tokio::runtime::Handle,
        ctx: &egui::Context,
        fut: F,
        changed: P,
    ) -> Self
    where
        F: Future<Output = T> + Send + 'static,
        P: FnOnce(&T) -> bool + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let ctx = ctx.clone();
        rt.spawn(async move {
            let value = fut.await;
            let wake = changed(&value);
            let _ = tx.send(value);
            if wake {
                ctx.request_repaint();
            }
        });
        Self { rx: Some(rx) }
    }

    /// Spawns a dedicated OS thread (for native dialogs or blocking OS probes)
    /// and wakes egui when done.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    pub(super) fn spawn_thread<F>(ctx: &egui::Context, work: F) -> Self
    where
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        });
        Self { rx: Some(rx) }
    }
}

impl<T> BgTask<T> {
    /// Returns whether a background computation is currently in flight.
    pub(super) fn is_running(&self) -> bool {
        self.rx.is_some()
    }

    /// Cancels tracking of the current task (dropping the receiver).
    pub(super) fn clear(&mut self) {
        self.rx = None;
    }

    /// Polls for completion, distinguishing an idle/pending task from a closed
    /// sender. Resets the task to idle on `Ready` or `Closed`.
    pub(super) fn poll_state(&mut self) -> PollState<T> {
        let Some(rx) = self.rx.as_mut() else {
            return PollState::Pending;
        };
        match rx.try_recv() {
            Ok(value) => {
                self.rx = None;
                PollState::Ready(value)
            }
            Err(TryRecvError::Empty) => PollState::Pending,
            Err(TryRecvError::Closed) => {
                self.rx = None;
                PollState::Closed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn bg_task_spawns_and_delivers_once() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ctx = egui::Context::default();
        let mut task = BgTask::spawn(rt.handle(), &ctx, async { 42u32 });
        assert!(task.is_running());

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got = None;
        while Instant::now() < deadline {
            if let PollState::Ready(v) = task.poll_state() {
                got = Some(v);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got, Some(42));
        assert!(!task.is_running());
        assert_eq!(task.poll_state(), PollState::Pending);
    }

    #[test]
    fn bg_task_spawn_thread_delivers_value() {
        let ctx = egui::Context::default();
        let mut task = BgTask::spawn_thread(&ctx, || "ready".to_string());
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got = None;
        while Instant::now() < deadline {
            if let PollState::Ready(v) = task.poll_state() {
                got = Some(v);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got.as_deref(), Some("ready"));
        assert!(!task.is_running());
    }
}
