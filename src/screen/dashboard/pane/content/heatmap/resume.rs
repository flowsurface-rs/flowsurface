use super::*;
use std::{ops::ControlFlow, time::Duration};

const REPLAY_BUDGET: Duration = Duration::from_millis(4);

#[derive(Default)]
pub(super) enum Resume {
    #[default]
    Idle,
    Requested,
    Replaying(Replay),
}

impl Resume {
    pub(super) fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub(super) fn in_progress(&self) -> bool {
        matches!(self, Self::Replaying(_))
    }
}

pub(super) struct Replay {
    history: Box<data::store::DepthReplay>,
    grid_start: UnixMs,
    norm: DepthProjection,
    range: view::NormRange,
    missing: bool,
}

impl Replay {
    fn advance(
        &mut self,
        grid: &mut GridRing,
        peaks: &mut view::Peaks,
        scale: f32,
        deadline: Instant,
    ) -> bool {
        let p = self.history.projection();
        let watermark = self.history.watermark();
        self.history
            .advance(|mut update, book| {
                if update.time >= self.grid_start {
                    update.discontinuity |= std::mem::take(&mut self.missing);
                    grid.replay_column(p, update, book, scale, self.range);
                }
                if update.time >= self.norm.start && update.time <= self.norm.end {
                    peaks.record(update.time, book);
                }
                if Instant::now() >= deadline && update.seq < watermark {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_continue()
    }
}

impl HeatmapShader {
    fn start_resume(
        &mut self,
        history: DepthHistoryView<'_>,
        w: &ViewWindow,
        center: Price,
    ) -> Replay {
        let mut p = self.projection();
        let ms = p.interval.to_milliseconds();
        let latest = p.end.as_u64();
        let steps = w.steps_per_y_bin.max(1);
        let grid = &mut self.depth_grid;
        let force = self.rebuild_policy.take_force_rebuild_from_historical();
        let incompatible =
            grid.should_full_rebuild(grid.steps_per_y_bin(), steps, center, p.step, force);
        let start = grid.resume_start(latest, ms).filter(|_| !incompatible);
        let grid_start = match start {
            Some(time) => UnixMs::new(time),
            None => {
                grid.begin_replay(ms, center, steps);
                UnixMs::new(GridRing::horizon_time_window_ms(latest, ms).0).floor_to(p.interval)
            }
        };
        let missing = start.is_some() && history.oldest_time().floor_to(p.interval) > grid_start;
        let mut norm = view::norm_projection(p, w, w.latest_vis.saturating_add(ms));
        norm.start = norm.start.max(history.oldest_time().floor_to(p.interval));
        let range = view::NormRange::new(
            w,
            norm,
            self.ticker_info.market_type(),
            view::DepthFilter::new(self.config.order_size_filter),
        );
        let norm_start = self.depth_norm.peaks.resume(range, norm);
        p.start = grid_start.min(norm_start.unwrap_or(grid_start));
        Replay {
            history: Box::new(
                history
                    .snapshot(p)
                    .into_replay(grid.replay_bounds(p.step, range)),
            ),
            grid_start,
            norm,
            range,
            missing,
        }
    }

    pub(super) fn advance_resume(
        &mut self,
        history: DepthHistoryView<'_>,
        w: &ViewWindow,
        center: Price,
    ) -> bool {
        if self.scene.upload_pending() {
            return false;
        }
        let deadline = Instant::now() + REPLAY_BUDGET;
        loop {
            if matches!(self.resume, Resume::Requested) {
                self.resume = Resume::Replaying(self.start_resume(history, w, center));
            }
            let Resume::Replaying(replay) = &mut self.resume else {
                return true;
            };
            if !replay.advance(
                &mut self.depth_grid,
                &mut self.depth_norm.peaks,
                self.qty_scale,
                deadline,
            ) {
                return false;
            }
            self.depth_norm.peaks.extend_through(replay.norm.end);
            let latest = history.latest().1;
            if self.depth_grid.steps_per_y_bin() != w.steps_per_y_bin.max(1)
                || self.depth_grid.should_recenter(center, self.step)
            {
                self.resume = Resume::Requested;
            } else if replay.history.watermark() == latest.seq {
                break;
            } else {
                // Keep the same normalization range while draining updates that arrived mid-replay.
                let p = replay.history.projection();
                let start = p.end.floor_to(p.interval);
                replay.grid_start = start;
                replay.missing = history.oldest_time().floor_to(p.interval) > start;
                replay.norm.end = latest.time;
                *replay.history = history
                    .snapshot(DepthProjection {
                        start,
                        end: latest.time,
                        ..p
                    })
                    .into_replay(self.depth_grid.replay_bounds(p.step, replay.range));
            }
            if Instant::now() >= deadline {
                return false;
            }
        }
        self.resume = Resume::Idle;
        self.depth_norm.invalidate();
        self.scene
            .params
            .set_steps_per_y_bin(self.depth_grid.steps_per_y_bin());
        self.rebuild_policy = view::RebuildPolicy::immediate();
        self.data_gen = self.data_gen.wrapping_add(1);
        self.canvas_invalidation.mark_all();
        true
    }
}
