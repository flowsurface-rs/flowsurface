use super::super::super::Cancellation;
use super::*;
use std::{ops::ControlFlow, sync::Arc};

enum State {
    Idle,
    Requested,
    Running(u64),
}

#[derive(Default)]
pub(super) struct Reconstruction {
    job: Option<BackgroundJob<RebuildSettings, RebuildWork, Rebuilt>>,
}

impl Reconstruction {
    pub(super) fn request(&mut self) {
        self.job = Some(BackgroundJob::default());
    }

    fn finish(&mut self) {
        self.job = None;
    }

    fn state(&self) -> State {
        match &self.job {
            None => State::Idle,
            Some(job) => job.pending_job().map_or(State::Requested, State::Running),
        }
    }

    pub(super) fn is_active(&self) -> bool {
        !matches!(self.state(), State::Idle)
    }

    pub(super) fn is_running(&self) -> bool {
        matches!(self.state(), State::Running(_))
    }

    fn launch(
        &mut self,
        settings: RebuildSettings,
        work: RebuildWork,
    ) -> Option<iced::Task<BackgroundMessage>> {
        let job = self.job.as_mut()?;
        job.prepare(settings, work);
        let worker = job.launch(RebuildWork::run)?;
        Some(iced::Task::perform(worker, |job_id| {
            BackgroundMessage::Reconstructed { job_id }
        }))
    }

    fn poll(&mut self, id: u64) -> Option<(RebuildSettings, Rebuilt)> {
        let done = self.job.as_mut()?.poll(id)?;
        Some((done.snapshot, done.output))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct RebuildSettings {
    paused_at: Option<u64>,
    filter: view::DepthFilter,
}

impl RebuildSettings {
    pub(super) fn latest(self, live: u64) -> u64 {
        self.paused_at.unwrap_or(live).max(1)
    }
}

pub(super) struct GridWork {
    history: DepthHistorySnapshot,
    norm: DepthProjection,
    range: view::NormRange,
    anchor: Price,
    steps: i64,
    scale: f32,
}

impl GridWork {
    pub(super) fn run(
        self,
        grid: &mut GridRing,
        peaks: &mut view::Peaks,
        cancelled: impl Fn() -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        grid.rebuild_from_historical(
            peaks,
            self.norm,
            &self.history,
            cancelled,
            self.anchor,
            self.steps,
            self.scale,
            self.range,
        )
    }
}

struct RebuildWork {
    work: GridWork,
    grid: GridRing,
    trades: HeatmapTrades,
    batches: Vec<Arc<[exchange::Trade]>>,
    cutoff: UnixMs,
}

struct Rebuilt {
    grid: GridRing,
    peaks: view::Peaks,
    trades: HeatmapTrades,
}

impl RebuildWork {
    fn run(mut self, cancelled: Cancellation) -> Option<Rebuilt> {
        cancelled.check().continue_value()?;
        let mut peaks = view::Peaks::default();
        self.work
            .run(&mut self.grid, &mut peaks, || cancelled.check())
            .continue_value()?;
        for batch in self.batches {
            cancelled.check().continue_value()?;
            self.trades
                .ingest_trades(batch.iter().filter(|t| t.time >= self.cutoff));
        }
        Some(Rebuilt {
            grid: self.grid,
            peaks,
            trades: self.trades,
        })
    }
}

impl HeatmapShader {
    pub(super) fn rebuild_settings(&self, latest: u64) -> RebuildSettings {
        RebuildSettings {
            paused_at: self
                .anchor
                .is_paused()
                .then(|| self.anchor.effective_render_latest_time(latest)),
            filter: view::DepthFilter::new(self.config.order_size_filter),
        }
    }

    pub(super) fn grid_work(
        &self,
        history: DepthHistoryView<'_>,
        w: &ViewWindow,
        anchor: Price,
        settings: RebuildSettings,
    ) -> GridWork {
        let projection = self.projection();
        let interval = projection.interval;
        let ms = interval.to_milliseconds();
        let (oldest, newest) =
            GridRing::horizon_time_window_ms(settings.latest(projection.end.as_u64()), ms);
        let grid = DepthProjection {
            start: UnixMs::new(oldest).floor_to(interval),
            end: UnixMs::new(newest)
                .floor_to(interval)
                .saturating_add(ms - 1),
            ..projection
        };
        let norm = view::norm_projection(projection, w, w.latest_vis.saturating_add(w.aggr_time));
        let market = self.ticker_info.market_type();
        GridWork {
            history: history.snapshot_pair(grid, norm),
            norm,
            range: view::NormRange::new(w, norm, market, settings.filter),
            steps: w.steps_per_y_bin.max(1),
            anchor,
            scale: self.qty_scale,
        }
    }

    pub(super) fn reconstruct(
        &mut self,
        store: &data::TickerStore,
    ) -> Option<iced::Task<BackgroundMessage>> {
        if let State::Running(id) = self.reconstruction.state() {
            self.complete_reconstruction(id, store);
        }
        if !matches!(self.reconstruction.state(), State::Requested) {
            return None;
        }

        self.sync_depth_from_store(store);
        let history = store.depth_history(self.depth_subscription?)?;
        let w = self.compute_view_window(self.viewport_size_px()?)?;
        let base = self.anchor.effective_base_price(self.base_price)?;
        let anchor = self.scene.price_at_center(base, self.step)?;
        let settings = self.rebuild_settings(self.latest_time?.as_u64());
        let work = self.grid_work(history, &w, anchor, settings);
        let cutoff = self.history_cutoff()?;
        let (cursor, batches) = store.live_trade_snapshot(self.ticker_info, cutoff);
        self.trade_cursor = cursor;

        self.reconstruction.launch(
            settings,
            RebuildWork {
                work,
                grid: std::mem::take(&mut self.depth_grid),
                trades: HeatmapTrades::new(self.basis, self.step),
                batches,
                cutoff,
            },
        )
    }

    fn can_apply_reconstruction(
        &self,
        store: &data::TickerStore,
        settings: RebuildSettings,
        grid: &GridRing,
        size: iced::Size,
    ) -> bool {
        let Some(history) = self.depth_subscription.and_then(|s| store.depth_history(s)) else {
            return false;
        };
        let Some(window) = self.compute_view_window(size) else {
            return false;
        };
        let mut cursor = self.depth_cursor;

        !matches!(history.changes(&mut cursor), DepthChanges::Reset)
            && !store.live_trades_evicted(self.ticker_info, self.trade_cursor)
            && self
                .latest_time
                .is_some_and(|time| self.rebuild_settings(time.as_u64()) == settings)
            && grid.steps_per_y_bin() == window.steps_per_y_bin.max(1)
    }

    pub(super) fn complete_reconstruction(&mut self, job_id: u64, store: &data::TickerStore) {
        let Some((settings, rebuilt)) = self.reconstruction.poll(job_id) else {
            return;
        };
        let Some(size) = self.viewport_size_px() else {
            return;
        };
        if !self.can_apply_reconstruction(store, settings, &rebuilt.grid, size) {
            return;
        }

        self.reconstruction.finish();
        self.depth_grid = rebuilt.grid;
        self.depth_norm.peaks = rebuilt.peaks;
        self.trades = rebuilt.trades;
        self.scene
            .params
            .set_steps_per_y_bin(self.depth_grid.steps_per_y_bin());
        self.rebuild_policy = view::RebuildPolicy::immediate();
        self.data_gen = self.data_gen.wrapping_add(1);

        self.sync_depth_from_store(store);
        if self.rebuild_policy.take_force_rebuild_from_historical()
            || self
                .anchor
                .effective_base_price(self.base_price)
                .and_then(|base| self.scene.price_at_center(base, self.step))
                .is_some_and(|center| self.depth_grid.should_recenter(center, self.step))
        {
            self.reconstruction.request();
            return;
        }
        self.ingest_trades_from_store(store);

        self.scene
            .sync_heatmap_upload_from_grid(&mut self.depth_grid, true);
        self.prepare_scene(Instant::now(), store, size);
        self.canvas_invalidation.mark_all();
        self.canvas_invalidation.apply(&self.canvas_caches);
    }
}
