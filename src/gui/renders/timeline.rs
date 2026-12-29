//! Queue and execution intervals from the same records as Jobs.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Span {
    queued: u64,
    start: Option<u64>,
    end: u64,
}

fn span(job: &PoolJobItem, now: u64) -> Option<Span> {
    let start = job.started_ms.filter(|t| *t > 0);
    let queued = job.queued_ms.filter(|t| *t > 0).or(start)?;
    let end = if job.is_active() {
        now
    } else {
        job.finished_ms?
    };
    Some(Span {
        queued: queued.min(start.unwrap_or(queued)),
        start,
        end: end.max(start.unwrap_or(queued)),
    })
}

impl RendersView {
    pub(super) fn timeline<'a>(
        &mut self,
        ui: &mut Ui,
        jobs: &'a [PoolJobItem],
        now: u64,
        local: &str,
    ) -> Option<&'a PoolJobItem> {
        ui.horizontal_wrapped(|ui| {
            ui.heading("Job timeline");
            widgets::segmented(
                ui,
                &mut self.timeline_minutes,
                "History",
                &[
                    (0, "Fit", "Fit available job history"),
                    (15, "15 min", "Last 15 minutes"),
                    (60, "1 hour", "Last hour"),
                    (1440, "24 hours", "Last day"),
                ],
            );
        });
        let mut rows: Vec<_> = jobs
            .iter()
            .filter_map(|item| Some((item, span(item, now)?)))
            .collect();
        let right = if self.timeline_minutes == 0 {
            rows.iter()
                .map(|(_, s)| s.end)
                .max()
                .unwrap_or(now)
                .min(now)
        } else {
            now
        };
        let left = if self.timeline_minutes == 0 {
            rows.iter()
                .map(|(_, s)| s.queued)
                .min()
                .unwrap_or(now)
                .min(right.saturating_sub(1000))
        } else {
            now.saturating_sub(self.timeline_minutes * 60_000)
        };
        let missing = jobs.len() - rows.len();
        rows.retain(|(_, s)| s.end >= left && s.queued <= now);
        rows.sort_by_key(|(item, s)| {
            (
                item.computer != local,
                &item.computer,
                std::cmp::Reverse(s.queued),
            )
        });
        ui.horizontal_wrapped(|ui| {
            ui.weak(format!("{} jobs", rows.len()));
            ui.colored_label(theme::AMBER, "Queue");
            ui.label("Execution by computer");
            ui.colored_label(theme::RED, "Failed");
            if missing > 0 {
                ui.weak(format!("{missing} without timing"));
            }
        });
        if rows.is_empty() {
            empty_note(
                ui,
                "No timed jobs in this range. Jobs lists all available records.",
            );
            return None;
        }

        let width = ui.available_width();
        let gutter = (width * 0.27).clamp(154.0, 260.0);
        let (axis, _) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
        let painter = ui.painter();
        let from = axis.left() + gutter;
        let to = axis.right() - 8.0;
        let window = right.saturating_sub(left).max(1);
        let position = |time: u64| {
            from + (to - from) * (time.saturating_sub(left) as f64 / window as f64).min(1.0) as f32
        };
        let historical = right < now;
        if historical {
            widgets::text(
                painter,
                axis.left_center(),
                Align2::LEFT_CENTER,
                format!("Ended {}", ago(Duration::from_millis(now - right))),
                theme::regular(11.5),
                theme::MUTED,
                gutter - 8.0,
            );
        }
        for tick in 0..=4 {
            let seconds = (window as f64 / 1000.0) * (1.0 - tick as f64 / 4.0);
            let label = if tick == 4 {
                if historical { "End" } else { "Now" }.to_owned()
            } else if seconds >= 86400.0 {
                format!("-{:.1} d", seconds / 86400.0)
            } else if seconds >= 3600.0 {
                format!("-{:.1} h", seconds / 3600.0)
            } else if seconds >= 60.0 {
                format!("-{:.1} min", seconds / 60.0)
            } else {
                format!("-{seconds:.1} s")
            };
            let align = match tick {
                0 => Align2::LEFT_CENTER,
                4 => Align2::RIGHT_CENTER,
                _ => Align2::CENTER_CENTER,
            };
            painter.text(
                pos2(from + (to - from) * tick as f32 / 4.0, axis.center().y),
                align,
                label,
                theme::mono(11.0),
                theme::MUTED,
            );
        }
        let mut previous = "";
        let mut selected = None;
        let mut reveal = false;
        for (job, interval) in rows {
            let color = self.computer_color(&job.computer, local);
            if job.computer != previous {
                previous = &job.computer;
                ui.colored_label(color, RichText::new(previous).strong());
            }
            let (row, response) = ui.allocate_exact_size(vec2(width, 31.0), Sense::click());
            let response = response.on_hover_cursor(CursorIcon::PointingHand);
            let picked = self.selected_run.as_deref() == Some(&job.run_id);
            if response.clicked() {
                self.selected_run = (!picked).then(|| job.run_id.clone());
                if !picked {
                    self.selected_node = self
                        .peers
                        .iter()
                        .find(|p| self.on_node(&job.computer, &p.device))
                        .map(|p| p.device.clone())
                        .or_else(|| Some(local.to_owned()));
                    reveal = true;
                    self.open_jobs.insert(job.run_id.clone());
                }
            }
            let painter = ui.painter_at(row);
            let highlight = self.selected_run.as_deref() == Some(&job.run_id);
            painter.rect_filled(
                row,
                5,
                if highlight {
                    theme::ACCENT_SOFT
                } else if response.hovered() {
                    theme::HOVER
                } else {
                    theme::RAISED
                },
            );
            for tick in 0..=4 {
                let x = from + (to - from) * tick as f32 / 4.0;
                painter.vline(x, row.y_range(), Stroke::new(1.0, theme::LINE_STRONG));
            }
            widgets::text(
                &painter,
                row.left_center() + vec2(9.0, 0.0),
                Align2::LEFT_CENTER,
                &job.label,
                theme::regular(12.5),
                theme::TEXT,
                gutter - 18.0,
            );
            let bar = |a: u64, b: u64, tint: Color32| {
                if b < left || a > now {
                    return;
                }
                let x = position(a).min(to - 4.0);
                let bounds = Rect::from_min_max(
                    pos2(x, row.top() + 6.0),
                    pos2(position(b).max(x + 4.0), row.bottom() - 6.0),
                );
                painter.rect_filled(bounds, 3, tint.gamma_multiply(0.62));
                painter.vline(x, bounds.y_range(), Stroke::new(2.0, tint));
            };
            if interval.start.is_none_or(|s| s > interval.queued) {
                bar(
                    interval.queued,
                    interval.start.unwrap_or(interval.end),
                    theme::AMBER,
                );
            }
            if let Some(start) = interval.start {
                let tint = match job.status.as_str() {
                    "failed" | "timed_out" | "lost" => theme::RED,
                    "paused" => theme::AMBER,
                    _ => color,
                };
                bar(start, interval.end, tint);
            }
            let detail = format!(
                "{} · {} · {}",
                job.label,
                job.status,
                job_timing_text(job, now)
            );
            response.on_hover_text(detail);
            if highlight {
                selected = Some(job);
            }
        }
        if reveal {
            ui.scroll_to_cursor(Some(egui::Align::Center));
        }
        if selected.is_some() {
            ui.separator();
        } else {
            ui.weak("Select a row to inspect the job and its logs.");
        }
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_live_and_finished_times_have_distinct_endpoints() {
        let mut view = RendersView::default();
        view.guards
            .insert("studio".into(), super::super::tests::sample_guard("studio"));
        let mut jobs = merge_pool_jobs(&view.guards, &view.local_jobs, &view.remote_jobs, "studio");
        assert_eq!(
            span(&jobs[1], 10_000),
            Some(Span {
                queued: 9_500,
                start: None,
                end: 10_000
            })
        );
        let job = &mut jobs[0];
        job.queued_ms = Some(8_000);
        assert_eq!(
            span(job, 10_000),
            Some(Span {
                queued: 8_000,
                start: Some(9_000),
                end: 10_000
            })
        );
        job.status = "done".into();
        assert!(span(job, 11_000).is_none());
        job.finished_ms = Some(9_800);
        assert_eq!(span(job, 11_000).unwrap().end, 9_800);
    }
}
