use crate::widget::chart::heatmap::{
    self as heatmap_widget, DEFAULT_Y_AXIS_GUTTER, HeatmapShaderWidget, InstanceBuilder,
    scene::{
        Scene,
        depth_grid::{GridRing, HeatmapPalette},
    },
    ui::{
        CanvasCaches, CanvasInvalidation, axisx::AxisXLabelCanvas, axisy::AxisYLabelCanvas,
        overlay::OverlayCanvas,
    },
    view::{self, ViewConfig, ViewInputs, ViewWindow},
};

use super::super::BackgroundJob;
use crate::screen::dashboard::pane::ChartAction as Action;
use crate::screen::dashboard::pane::settings::HeatmapIndicatorMessage;
use crate::widget::chart::LinkedCrosshair;
use data::chart::Basis;
use data::chart::heatmap::HeatmapTrades;
use data::chart::heatmap::indicators::{
    DepthDistance, DepthReplayResult, DepthSource, HeatmapIndicator, HeatmapIndicatorConfig,
    HeatmapIndicators, HeatmapPanel, HeatmapReplay,
};
use data::store::{
    DepthChanges, DepthCursor, DepthHistorySnapshot, DepthHistoryView, DepthProjection, DepthUpdate,
};
use enum_map::EnumMap;
use exchange::depth::Depth;
use exchange::unit::{Price, PriceStep};
use exchange::{TickerInfo, UnixMs};

use std::time::Instant;

// Volume strip
const STRIP_HEIGHT_FRAC: f32 = 0.10;

// Debounce heavy CPU rebuilds (notably `rebuild_from_historical`) during interaction
const REBUILD_DEBOUNCE_MS: u64 = 250;

// Volume profile width as % of viewport width
const VOLUME_PROFILE_WIDTH_PCT: f32 = 0.10;

// Depth profile width in pixels fixed
const DEPTH_PROFILE_WIDTH_PX: f32 = 160.0;

pub type Message = heatmap_widget::Message;

#[derive(Debug, Clone)]
pub enum BackgroundMessage {
    ReplayCompleted { job_id: u64 },
}

pub enum HeatmapContent {
    Active(Box<HeatmapShader>),
    Parked(HeatmapIndicatorConfig),
}

impl HeatmapContent {
    pub fn indicator_config(&self) -> &HeatmapIndicatorConfig {
        match self {
            Self::Active(chart) => chart.indicator_config(),
            Self::Parked(config) => config,
        }
    }

    pub fn set_indicator_config(&mut self, config: HeatmapIndicatorConfig) {
        match self {
            Self::Active(chart) => {
                chart.set_indicator_config(config);
            }
            Self::Parked(previous) => *previous = config,
        }
    }

    pub fn park(&mut self) {
        if let Self::Active(chart) = self {
            *self = Self::Parked(chart.indicator_config().clone());
        }
    }

    pub fn invalidate_linked_crosshair(&mut self, ticker: exchange::Ticker) {
        if let Self::Active(chart) = self {
            chart.invalidate_linked_crosshair(ticker);
        }
    }

    pub fn linked_crosshair(&self) -> Option<LinkedCrosshair> {
        match self {
            Self::Active(chart) => chart.linked_crosshair(),
            Self::Parked(_) => None,
        }
    }
}

pub struct HeatmapShader {
    pub last_tick: Option<Instant>,
    scene: Scene,
    viewport: Option<iced::Rectangle>,
    cursor_pos: Option<iced::Point>,
    palette: Option<HeatmapPalette>,
    instances: InstanceBuilder,
    canvas_caches: CanvasCaches,
    canvas_invalidation: CanvasInvalidation,

    step: PriceStep,
    pub basis: Basis,
    pub ticker_info: TickerInfo,
    depth_subscription: Option<data::store::DepthSubscription>,
    depth_cursor: DepthCursor,
    pub config: data::chart::heatmap::Config,
    trades: HeatmapTrades,
    trade_cursor: data::store::LiveTradeCursor,
    latest_time: Option<UnixMs>,
    latest_levels: Vec<(Price, exchange::unit::Qty, bool)>,

    base_price: Option<Price>,
    clock: view::FrameClock,
    anchor: view::Anchor,
    y_axis_gutter: iced::Length,

    depth_grid: GridRing,
    depth_norm: view::DepthNormCache,
    data_gen: u64,
    qty_scale: f32,
    rebuild_policy: view::RebuildPolicy,
    indicators: HeatmapIndicators,
    indicator_panels: EnumMap<HeatmapPanel, heatmap_widget::scene::indicator::Panel>,
    depth_distance_input: String,
    replay: BackgroundJob<HeatmapReplay, DepthHistorySnapshot, (u64, u64, DepthReplayResult)>,
    replay_requested: Option<HeatmapReplay>,
}

impl HeatmapShader {
    pub fn new(
        basis: Basis,
        step: PriceStep,
        ticker_info: TickerInfo,
        config: Option<data::chart::heatmap::Config>,
        indicators: HeatmapIndicatorConfig,
    ) -> Self {
        let trades = HeatmapTrades::new(basis, step);

        let qty_scale: f32 = match exchange::unit::qty::volume_size_unit() {
            exchange::SizeUnit::Base => {
                let min_qty_f: f32 = ticker_info.min_qty.into();
                1.0 / min_qty_f
            }
            exchange::SizeUnit::Quote => 1.0,
        };

        let depth_distance_input = indicators.distance.to_string();
        Self {
            indicators: HeatmapIndicators::new(indicators, ticker_info.exchange().venue()),
            indicator_panels: EnumMap::default(),
            depth_distance_input,
            replay: BackgroundJob::default(),
            replay_requested: None,
            last_tick: None,
            scene: Scene::new(),
            viewport: None,
            cursor_pos: None,
            palette: None,
            qty_scale,
            latest_time: None,
            latest_levels: Vec::new(),
            step,
            basis,
            ticker_info,
            depth_subscription: None,
            depth_cursor: Default::default(),
            trades,
            trade_cursor: Default::default(),
            base_price: None,
            clock: view::FrameClock::new(),
            y_axis_gutter: DEFAULT_Y_AXIS_GUTTER,
            instances: InstanceBuilder::default(),
            canvas_caches: CanvasCaches::default(),
            canvas_invalidation: CanvasInvalidation::default(),
            depth_grid: GridRing::default(),
            depth_norm: view::DepthNormCache::new(),
            data_gen: 1,
            rebuild_policy: view::RebuildPolicy::Idle,
            anchor: view::Anchor::default(),
            config: config.unwrap_or_default(),
        }
    }

    pub fn update(&mut self, message: Message) {
        match message {
            Message::IndicatorYRangeChanged { kind, range } => {
                self.indicator_panels[kind].set_range(range);
            }
            Message::PanelSplitChanged { index, split } => {
                self.indicators.set_panel_split(index, split);
                self.canvas_invalidation.mark_all();
            }
            Message::BoundsChanged { plot, cursor_pos } => {
                self.viewport = (plot.width >= 1.0 && plot.height >= 1.0).then_some(plot);
                self.cursor_pos = cursor_pos;
                self.canvas_invalidation.mark_all();

                self.rebuild_policy = self.rebuild_policy.promote_to_immediate();
            }
            Message::DragZoomAxisXKeepAnchor {
                factor,
                anchor_screen_x,
                viewport_w,
            } => {
                self.scene.zoom_column_world_keep_screen_anchor(
                    factor,
                    anchor_screen_x,
                    viewport_w,
                );
                self.canvas_invalidation.mark_axis_x_motion();

                let resumed = self.try_resume_if_x0_visible();
                self.try_rebuild_instances();
                if !resumed {
                    self.rebuild_policy = self.rebuild_policy.mark_input(Instant::now());
                }
            }
            Message::PanDeltaPx(delta_px) => {
                let cam_scale = self.scene.camera.scale();

                let dx_world = delta_px.x / cam_scale;
                let dy_world = delta_px.y / cam_scale;

                self.scene.camera.offset[0] -= dx_world;
                self.scene.camera.offset[1] -= dy_world;
                self.canvas_invalidation.mark_axes_motion();

                let resumed = self.try_resume_if_x0_visible();
                self.try_rebuild_instances();
                if !resumed {
                    self.rebuild_policy = self.rebuild_policy.mark_input(Instant::now());
                }
            }
            Message::ZoomAt { factor, cursor } => {
                let Some(size) = self.viewport_size_px() else {
                    return;
                };

                let current_scale = self.scene.camera.scale();
                let desired_scale = current_scale * factor;

                let Some((min_scale, max_scale)) = self.scene.cell.camera_scale_bounds_for_pixels()
                else {
                    return;
                };

                let target_scale = desired_scale.clamp(min_scale, max_scale);

                self.scene.camera.zoom_at_cursor_to_scale(
                    target_scale,
                    cursor.x,
                    cursor.y,
                    size.width,
                    size.height,
                );
                self.canvas_invalidation.mark_axes_motion();

                let resumed = self.try_resume_if_x0_visible();
                self.try_rebuild_instances();
                self.force_rebuild_if_ybin_changed();

                if !resumed {
                    self.rebuild_policy = self.rebuild_policy.mark_input(Instant::now());
                }
            }
            Message::ScrolledAxisY {
                factor,
                cursor_y,
                viewport_h,
            } => {
                self.scene.zoom_row_h_at(factor, cursor_y, viewport_h);
                self.canvas_invalidation.mark_axis_y_motion();

                self.try_rebuild_instances();
                self.force_rebuild_if_ybin_changed();

                self.rebuild_policy = self.rebuild_policy.mark_input(Instant::now());
            }
            Message::ScrolledAxisX {
                factor,
                cursor_x,
                viewport_w,
            } => {
                self.scene
                    .zoom_column_world_at(factor, cursor_x, viewport_w);
                self.canvas_invalidation.mark_axis_x_motion();

                let resumed = self.try_resume_if_x0_visible();
                self.try_rebuild_instances();
                if !resumed {
                    self.rebuild_policy = self.rebuild_policy.mark_input(Instant::now());
                }
            }
            Message::AxisYDoubleClicked => {
                self.scene.camera.offset[1] = 0.0;
                self.canvas_invalidation.mark_axis_y_motion();

                self.try_rebuild_instances();
                self.force_rebuild_if_ybin_changed();

                self.rebuild_policy = self.rebuild_policy.mark_input(Instant::now());
            }
            Message::AxisXDoubleClicked => {
                if let Some(size) = self.viewport_size_px() {
                    self.scene
                        .camera
                        .reset_to_live_edge(size.width, false, false);
                    self.scene.set_default_column_width();
                    self.canvas_invalidation.mark_axis_x_motion();

                    let resumed = self.try_resume_if_x0_visible();
                    self.try_rebuild_instances();
                    if !resumed {
                        self.rebuild_policy = self.rebuild_policy.mark_input(Instant::now());
                    }
                }
            }
            Message::PauseBtnClicked => {
                if let Some(size) = self.viewport_size_px() {
                    self.scene.camera.reset_to_live_edge(size.width, true, true);
                    self.canvas_invalidation.mark_axis_x_motion();

                    let resumed = self.try_resume_if_x0_visible();

                    self.try_rebuild_instances();

                    if !resumed {
                        self.rebuild_policy = self.rebuild_policy.mark_input(Instant::now());
                    }
                }
            }
            Message::CursorMoved(pos) => {
                self.cursor_pos = pos;
                self.canvas_invalidation
                    .mark_cursor_moved(self.anchor.is_paused());
            }
        }
        self.canvas_invalidation.apply(&self.canvas_caches);
    }

    pub fn view<'a>(
        &'a self,
        timezone: data::UserTimezone,
        pixel_ratio: crate::window::PixelRatio,
        crosshair: crate::widget::chart::CrosshairLink,
    ) -> iced::Element<'a, Message> {
        if self.base_price.is_none() {
            return iced::widget::center(
                iced::widget::text("Waiting for data...").size(crate::style::text_size::TITLE),
            )
            .into();
        }

        let scroll_ref_bucket = self.anchor.scroll_ref_bucket();
        let is_paused = self.anchor.is_paused();

        let time = self.time_view();
        let render_base_price = self.anchor.effective_base_price(self.base_price);

        let overlay_geometry = self.viewport.and_then(|vp| {
            view::OverlayGeometry::compute(
                &self.scene.camera,
                vp.size(),
                view::OverlayGeometryConfig {
                    depth_profile_col_width_px: DEPTH_PROFILE_WIDTH_PX,
                    volume_strip_height_pct: STRIP_HEIGHT_FRAC,
                    volume_profile_width_pct: VOLUME_PROFILE_WIDTH_PCT,
                },
            )
        });

        let x_axis = AxisXLabelCanvas {
            linked_time: None,
            cache: &self.canvas_caches.x_axis,
            time,
            timezone,
            plot_bounds: self.viewport,
            is_paused,
            is_x0_visible: self
                .viewport
                .map(|vp| self.scene.profile_start_visible_x0(vp.size())),
        };
        let y_axis = self.y_axis();

        let overlay = OverlayCanvas {
            scene: &self.scene,
            depth_grid: &self.depth_grid,
            base_price: render_base_price,
            step: self.step,
            scroll_ref_bucket,
            qty_scale: self.qty_scale,
            tooltip_cache: &self.canvas_caches.overlay,
            scale_labels_cache: &self.canvas_caches.scale_labels,
            geometry: overlay_geometry,
            is_paused,
            volume_strip_max_qty: self.instances.volume_strip_scale_max_qty,
            depth_profile_max_qty: self.instances.depth_profile_scale_max_qty,
            volume_profile_max_qty: self.instances.volume_profile_scale_max_qty,
            linked_cursor: None,
        };

        let chart = HeatmapShaderWidget::new(
            &self.scene,
            x_axis,
            y_axis,
            overlay,
            &self.indicators,
            self.ticker_info,
            &self.indicator_panels,
            pixel_ratio,
        )
        .with_crosshair_link(crosshair)
        .with_y_axis_gutter(self.y_axis_gutter);

        iced::widget::container(chart).padding(1).into()
    }

    fn linked_crosshair(&self) -> Option<LinkedCrosshair> {
        let pos = self.cursor_pos?;
        let plot = self.viewport?;
        let price = (pos.y < plot.height)
            .then(|| self.y_axis().price_at_y(pos.y, plot))
            .flatten();

        Some(LinkedCrosshair {
            time: self.time_view().time_at_x(pos.x, plot.width),
            ticker: self.ticker_info.ticker,
            price,
        })
    }

    fn time_view(&self) -> view::TimeView<'_> {
        let interval_ms = self.trades.interval.to_milliseconds();
        view::TimeView {
            camera: &self.scene.camera,
            latest_bucket: (self.anchor.render_latest_time() / interval_ms) as i64,
            interval_ms,
            column_world: self.scene.cell.width_world(),
            phase: self.anchor.x_phase_bucket(),
        }
    }

    fn y_axis(&self) -> AxisYLabelCanvas<'_> {
        AxisYLabelCanvas {
            linked_step: None,
            cache: &self.canvas_caches.y_axis,
            plot_bounds: self.viewport,
            is_paused: self.anchor.is_paused(),
            camera: &self.scene.camera,
            base_price: self.anchor.effective_base_price(self.base_price),
            step: self.step,
            row_h: self.scene.cell.height_world(),
            label_precision: self.ticker_info.min_ticksize,
        }
    }

    pub fn update_theme(&mut self, theme: &iced_core::Theme) {
        let palette = HeatmapPalette::from_theme(theme);
        self.palette = Some(palette);

        self.scene.sync_palette(self.palette.as_ref());
        self.canvas_invalidation.mark_all();
    }

    pub fn tick_size(&self) -> PriceStep {
        self.step
    }

    /// called periodically on every window frame
    /// to update time-based rendering and animate/scroll
    pub fn invalidate_linked_crosshair(&mut self, ticker: exchange::Ticker) {
        self.canvas_caches.x_axis.clear();
        self.canvas_caches.overlay.clear();
        if ticker == self.ticker_info.ticker {
            self.canvas_caches.y_axis.clear();
        }
    }

    pub fn invalidate(
        &mut self,
        now: Option<Instant>,
        store: &data::TickerStore,
    ) -> Option<Action> {
        let now_i = now.unwrap_or_else(Instant::now);
        self.last_tick = Some(now_i);

        if self.palette.is_none() {
            return Some(Action::RequestPalette);
        }
        let viewport_size = self.viewport_size_px()?;

        if self.latest_time.is_some() {
            let aggr_time = self.trades.interval.to_milliseconds();
            let x0_visible = self.scene.profile_start_visible_x0(viewport_size);

            let (frame_time, clock_jumped) = self.clock.time_at(now_i);
            let old_scroll_ref = self.anchor.scroll_ref_bucket();
            let state_change = self.anchor.tick_live_and_auto_follow(
                frame_time,
                aggr_time,
                x0_visible,
                self.base_price,
                clock_jumped,
            );

            if old_scroll_ref != self.anchor.scroll_ref_bucket() {
                self.rebuild_policy = self.rebuild_policy.promote_to_immediate();
                self.canvas_invalidation.mark_all();
            }
            self.auto_update_anchor(state_change);

            self.prepare_scene(now_i, store, viewport_size);

            if !self.anchor.is_paused() {
                self.canvas_invalidation.mark_axis_x();
                self.canvas_invalidation.mark_overlay_tooltip();
            }
        }

        self.canvas_invalidation.apply(&self.canvas_caches);
        None
    }

    pub fn depth_subscription(&self) -> Option<data::store::DepthSubscription> {
        self.depth_subscription
    }

    pub fn set_depth_subscription(&mut self, subscription: Option<data::store::DepthSubscription>) {
        if self.depth_subscription != subscription {
            self.depth_subscription = subscription;
            self.depth_cursor = Default::default();
        }
    }

    pub fn reconfigure(
        &mut self,
        basis: Basis,
        step: PriceStep,
        subscription: Option<data::store::DepthSubscription>,
        store: &data::TickerStore,
    ) {
        let Basis::Time(interval) = basis else { return };
        if self.step == step && self.basis == basis && self.depth_subscription == subscription {
            return;
        }
        let old_base = self.anchor.effective_base_price(self.base_price);
        let old_ms = self.trades.interval.to_milliseconds();
        let new_ms = interval.to_milliseconds();
        self.scene.camera.offset[0] *= old_ms as f32 / new_ms as f32;
        self.scene.camera.offset[1] *= self.step.units as f32 / step.units as f32;
        match &mut self.anchor {
            view::Anchor::Live {
                scroll_ref_bucket,
                render_latest_time,
                x_phase_bucket,
            }
            | view::Anchor::Paused {
                scroll_ref_bucket,
                render_latest_time,
                x_phase_bucket,
                ..
            } => {
                let time = render_latest_time
                    .saturating_add((*x_phase_bucket * old_ms as f32).round() as u64);
                *render_latest_time = time / new_ms * new_ms;
                *scroll_ref_bucket = (time / new_ms) as i64;
                *x_phase_bucket = (time % new_ms) as f32 / new_ms as f32;
            }
        }
        if let view::Anchor::Paused {
            frozen_base_price, ..
        } = &mut self.anchor
        {
            *frozen_base_price = frozen_base_price.map(|price| price.round_to_step(step));
        }
        self.basis = basis;
        self.step = step;
        self.depth_subscription = subscription;
        self.depth_cursor = Default::default();
        if subscription.and_then(|s| store.depth_history(s)).is_none() {
            self.reset_market();
        }
        self.sync_depth_from_store(store);
        if let (Some(old), Some(new)) =
            (old_base, self.anchor.effective_base_price(self.base_price))
        {
            self.scene.camera.offset[1] += (new.units - old.units) as f32 / self.step.units as f32
                * self.scene.cell.height_world();
        }

        self.ingest_trades_from_store(store);

        if let Some(viewport_size) = self.viewport_size_px() {
            self.prepare_scene(Instant::now(), store, viewport_size);
        }

        self.canvas_invalidation.apply(&self.canvas_caches);
    }

    fn prepare_scene(
        &mut self,
        now: Instant,
        store: &data::TickerStore,
        viewport_size: iced::Size<f32>,
    ) {
        if self.palette.is_none() {
            return;
        }

        let aggr_time = self.trades.interval.to_milliseconds();

        if let Some(w) = self.compute_view_window(viewport_size)
            && let Some(history) = self.depth_subscription.and_then(|s| store.depth_history(s))
        {
            self.invalidate_with_view_window(now, aggr_time, &w, history);
        }
    }

    fn reset_market(&mut self) {
        self.replay.cancel();
        self.replay_requested = None;
        self.indicators = HeatmapIndicators::new(
            self.indicator_config().clone(),
            self.ticker_info.exchange().venue(),
        );
        for panel in self.indicator_panels.values_mut() {
            panel.invalidate_data();
        }
        self.trades = HeatmapTrades::new(self.basis, self.step);
        self.trade_cursor = Default::default();
        self.latest_time = None;
        self.latest_levels.clear();
        self.base_price = None;
        self.depth_norm = view::DepthNormCache::new();
        self.scene.clear();
        self.depth_grid.reset();
        self.rebuild_policy = view::RebuildPolicy::immediate().request_rebuild_from_historical();
        self.canvas_invalidation.mark_all();
    }

    fn projection(&self) -> DepthProjection {
        DepthProjection {
            step: self.step,
            interval: self.trades.interval,
            start: self.history_cutoff().unwrap_or_default(),
            end: self.latest_time.unwrap_or_default(),
        }
    }

    pub fn sync_depth_from_store(&mut self, store: &data::TickerStore) {
        let Some(history) = self.depth_subscription.and_then(|s| store.depth_history(s)) else {
            if self.latest_time.is_some() {
                self.reset_market();
                self.depth_cursor = Default::default();
            }
            return;
        };
        let (depth, latest) = history.latest();
        let mut follows = self.depth_norm.peaks.follows(self.latest_time);
        match history.changes(&mut self.depth_cursor) {
            DepthChanges::Unchanged => return,
            DepthChanges::Reset => {
                follows = false;
                self.reset_market();
                self.depth_grid
                    .ensure_layout(self.trades.interval.to_milliseconds());
                self.latest_time = Some(latest.time);
                let start = self.history_cutoff().unwrap_or_default();
                self.latest_time = None;
                for &u in history.updates_after(0).filter(|u| u.time >= start) {
                    if let Some((bid, ask)) = u.best_bid.zip(u.best_ask) {
                        self.base_price = Some(((bid + ask) / 2).round_to_step(self.step));
                    }
                    self.observe(u);
                }
                self.replay_requested = self.indicators.replay_request();
            }
            DepthChanges::Incremental { after } => {
                let interval = self.trades.interval;
                let bucket = latest.time.floor_to(interval);
                let mut missed = None;
                for &u in history.updates_after(after) {
                    if u.time < bucket {
                        missed.get_or_insert(u.time);
                    }
                    self.observe(u);
                }
                if let Some(start) = missed {
                    history.project(
                        DepthProjection {
                            start,
                            end: bucket.saturating_sub(1),
                            ..self.projection()
                        },
                        |update, book| {
                            if follows {
                                self.depth_norm.peaks.record(update.time, book);
                            }
                            self.insert_depth(book, update, DepthSource::Reconstructed);
                        },
                    );
                }
            }
        }
        self.insert_depth(depth, latest, DepthSource::Live);
        self.latest_levels.clear();
        for (side, bid) in [(&depth.bids, true), (&depth.asks, false)] {
            for (&price, &qty) in side {
                let rounded = price.round_to_side_step(bid, self.step);
                if let Some((p, q, b)) = self.latest_levels.last_mut()
                    && *p == rounded
                    && *b == bid
                {
                    *q += qty;
                } else {
                    self.latest_levels.push((rounded, qty, bid));
                }
            }
        }
        if follows {
            self.depth_norm
                .peaks
                .append(latest.time, &self.latest_levels);
        }
        self.depth_norm.peaks.trim(
            history
                .oldest_time()
                .max(self.history_cutoff().unwrap_or_default()),
        );
    }

    fn observe(&mut self, u: DepthUpdate) {
        if u.discontinuity {
            let start = self
                .latest_time
                .map(|t| {
                    t.floor_to(self.trades.interval)
                        .saturating_add(self.trades.interval.to_milliseconds())
                })
                .unwrap_or(u.time);
            if start < u.time.floor_to(self.trades.interval) {
                self.indicators.break_coverage(start);
            }
            self.rebuild_policy = self
                .rebuild_policy
                .request_rebuild_from_historical()
                .promote_to_immediate();
        }
        self.indicators.observe_spread(u, self.trades.interval);
        self.latest_time = Some(u.time);
    }

    fn insert_depth(&mut self, depth: &Depth, update: DepthUpdate, source: DepthSource) {
        let update_t = update.time;
        let prev_effective_base = self.anchor.effective_base_price(self.base_price);

        let paused = self.anchor.is_paused();
        let is_interacting = matches!(self.rebuild_policy, view::RebuildPolicy::Debounced { .. });

        let aggr_interval = self.trades.interval;
        let aggr_time = aggr_interval.to_milliseconds();
        let rounded_t = update_t.floor_to(aggr_interval);
        let rounded_t_ms = rounded_t.as_u64();

        if let Some((bid, ask)) = update.best_bid.zip(update.best_ask) {
            let mid = (bid + ask) / 2;
            let mid_rounded = mid.round_to_step(self.step);
            self.anchor
                .apply_mid_price(mid_rounded, &mut self.base_price);
        }

        self.anchor
            .set_scroll_ref_bucket_if_zero((rounded_t_ms / aggr_time) as i64);

        self.depth_grid.ensure_layout(aggr_time);
        if self.indicator_config().depth {
            self.indicators.ingest(
                HeatmapPanel::Depth,
                depth,
                update_t,
                aggr_interval,
                source,
                self.step,
            );
        }

        if !paused {
            if update.discontinuity {
                self.depth_grid
                    .break_coverage((rounded_t_ms / aggr_time) as i64);
            }
            self.update_live_ring_and_scene(depth, rounded_t_ms, is_interacting);
        }

        self.data_gen = self.data_gen.wrapping_add(1);

        if (self.data_gen & 0x3F) == 0 {
            self.cleanup_old_data();
        }

        if !paused && !is_interacting {
            self.rebuild_policy = self.rebuild_policy.promote_to_immediate();
        }

        if self.anchor.effective_base_price(self.base_price) != prev_effective_base {
            self.refresh_y_axis_gutter();
            self.canvas_invalidation.mark_axis_y();
        }
    }

    fn ingest_trades_from_store(&mut self, store: &data::TickerStore) -> bool {
        let cutoff = self.history_cutoff();
        let mut trades = store
            .live_trades(self.ticker_info, &mut self.trade_cursor)
            .flat_map(|(_, rows)| rows)
            .filter(|trade| cutoff.is_none_or(|start| trade.time >= start))
            .peekable();
        if trades.peek().is_none() {
            return false;
        }

        self.trades.ingest_trades(trades);

        self.canvas_invalidation.mark_overlay_tooltip();
        self.canvas_invalidation.mark_overlay_scale_labels();
        true
    }

    pub(super) fn sync_trades(&mut self, store: &data::TickerStore) {
        if self.ingest_trades_from_store(store) {
            self.try_rebuild_instances();
        }
    }

    pub fn indicator_config(&self) -> &HeatmapIndicatorConfig {
        self.indicators.config()
    }

    pub fn depth_distance_input(&self) -> &str {
        &self.depth_distance_input
    }

    fn set_indicator_config(&mut self, config: HeatmapIndicatorConfig) -> bool {
        if self.indicator_config() == &config {
            return false;
        }

        for kind in HeatmapPanel::ALL {
            let previous = self.indicators.config();
            if (previous.is_enabled(kind.into()) && !config.is_enabled(kind.into()))
                || (kind == HeatmapPanel::Spread && previous.spread_unit != config.spread_unit)
                || (kind == HeatmapPanel::Depth && previous.distance != config.distance)
            {
                self.indicator_panels[kind] = Default::default();
            }
        }

        let overlays_changed = self.indicator_config().volume != config.volume
            || self.indicator_config().volume_profile != config.volume_profile;

        if self.indicator_config().distance != config.distance {
            self.depth_distance_input = config.distance.to_string();
        }

        if let Some(mut request) = self.indicators.reconfigure(config) {
            if let Some(queued) = self.replay_requested.take() {
                request.include(&queued);
            }
            self.replay_requested = Some(request);
        }
        self.replay_requested = self
            .replay_requested
            .take()
            .filter(|request| request.matches(self.indicator_config()));

        let obsolete = self
            .replay
            .snapshot()
            .is_some_and(|request| !request.matches(self.indicator_config()));
        if self.replay_requested.is_some() || obsolete {
            if let Some(request) = &mut self.replay_requested
                && let Some(previous) = self.replay.snapshot()
            {
                request.include(previous);
            }
            self.replay.cancel();
        }

        if overlays_changed {
            self.try_rebuild_instances();
        }

        self.canvas_invalidation.mark_all();
        true
    }

    pub fn rebuild_indicators(
        &mut self,
        store: &data::TickerStore,
    ) -> Option<iced::Task<BackgroundMessage>> {
        if let Some(job_id) = self.replay.pending_job() {
            self.complete_replay(job_id);
        }
        if self.replay.pending_job().is_some() {
            return None;
        }

        let request = self.replay_requested.take()?;
        let history = store
            .depth_history(self.depth_subscription?)?
            .snapshot(self.projection());
        self.replay.prepare(request.clone(), history);
        let worker = self.replay.launch(move |history, cancelled| {
            let output = request
                .run(&history, || cancelled.check())
                .continue_value()?;
            Some((history.generation, history.watermark, output))
        })?;

        Some(iced::Task::perform(worker, |job_id| {
            BackgroundMessage::ReplayCompleted { job_id }
        }))
    }

    pub fn update_background(&mut self, message: BackgroundMessage) {
        match message {
            BackgroundMessage::ReplayCompleted { job_id } => self.complete_replay(job_id),
        }
    }

    fn complete_replay(&mut self, job_id: u64) {
        let Some(completed) = self.replay.poll(job_id) else {
            return;
        };
        let (generation, watermark, output) = completed.output;
        if self.depth_cursor.includes(generation, watermark)
            && self
                .indicators
                .merge_replay(output, self.history_cutoff().unwrap_or_default())
        {
            self.canvas_invalidation.mark_all();
        }
    }

    pub fn update_indicator_settings(&mut self, message: HeatmapIndicatorMessage) -> bool {
        let mut config = self.indicator_config().clone();
        match message {
            HeatmapIndicatorMessage::SpreadUnit(unit) => config.spread_unit = unit,
            HeatmapIndicatorMessage::VolumeProfile(kind) => config.volume_profile = Some(kind),
            HeatmapIndicatorMessage::Enabled(kind, enabled) => config.set_enabled(kind, enabled),
            HeatmapIndicatorMessage::DistanceEdited(value) => {
                self.depth_distance_input = value;
                return false;
            }
            HeatmapIndicatorMessage::DistanceSubmitted => {
                let Some(distance) = DepthDistance::from_percent(&self.depth_distance_input) else {
                    return false;
                };
                self.depth_distance_input = distance.to_string();
                config.distance = distance;
            }
        }
        self.set_indicator_config(config)
    }

    pub fn visual_config(&self) -> data::chart::heatmap::Config {
        self.config
    }

    pub fn set_visual_config(&mut self, config: data::chart::heatmap::Config) {
        if self.config == config {
            return;
        }

        let prev = self.config;
        self.config = config;

        let order_filter_changed =
            prev.order_size_filter.to_bits() != self.config.order_size_filter.to_bits();
        let trade_visual_changed = prev.trade_size_filter.to_bits()
            != self.config.trade_size_filter.to_bits()
            || prev.trade_size_scale != self.config.trade_size_scale;

        self.canvas_invalidation.mark_overlay_tooltip();
        self.canvas_invalidation.mark_overlay_scale_labels();

        if trade_visual_changed || order_filter_changed {
            self.try_rebuild_instances();
        }

        if order_filter_changed {
            self.data_gen = self.data_gen.wrapping_add(1);
            self.rebuild_policy = self
                .rebuild_policy
                .request_rebuild_from_historical()
                .mark_input(Instant::now());
        }
    }

    fn history_cutoff(&self) -> Option<UnixMs> {
        let aggr_time = self.trades.interval.to_milliseconds();
        let keep_buckets: u64 = (self.depth_grid.tex_w().max(1)) as u64;
        let keep_ms = keep_buckets.saturating_mul(aggr_time);
        let cutoff = self.latest_time?.as_u64().saturating_sub(keep_ms);
        let cutoff_rounded = (cutoff / aggr_time) * aggr_time;
        Some(UnixMs::new(cutoff_rounded))
    }

    fn cleanup_old_data(&mut self) {
        // Keep CPU history aligned with what the ring can represent
        let Some(cutoff) = self.history_cutoff() else {
            return;
        };
        self.indicators.prune_before(cutoff);

        // Prune trades (TimeSeries datapoints are bucket timestamps)
        let keep = self.trades.datapoints.split_off(&cutoff);
        self.trades.datapoints = keep;
    }

    fn compute_view_window(&self, viewport_size: iced::Size) -> Option<ViewWindow> {
        let latest_time = self.latest_time?.as_u64();
        let base_price = self.anchor.effective_base_price(self.base_price)?;

        let cfg = ViewConfig {
            depth_profile_col_width_px: DEPTH_PROFILE_WIDTH_PX,
            volume_strip_height_pct: STRIP_HEIGHT_FRAC,
            volume_profile_width_pct: VOLUME_PROFILE_WIDTH_PCT,
            max_steps_per_y_bin: i64::from(self.depth_grid.tex_h()),
        };

        let latest_render = self.anchor.effective_render_latest_time(latest_time);
        let latest_data_for_view = if self.anchor.is_paused() && latest_render > 0 {
            latest_render
        } else {
            latest_time
        };

        let input = ViewInputs {
            aggr_time: self.trades.interval.to_milliseconds(),
            latest_time_data: latest_data_for_view,
            latest_time_render: latest_render,
            base_price,
            step: self.step,
            cell: self.scene.cell,
        };

        ViewWindow::compute(cfg, &self.scene.camera, viewport_size, input)
    }

    /// Rebuild only CPU overlay instances (profile/volume/trades). This is intended to be
    /// cheap enough to run during interaction, unlike [`GridRing::rebuild_from_historical()`].
    fn rebuild_instances(&mut self, w: &ViewWindow) {
        if !self.scene.has_depth_upload() {
            return;
        }

        let Some(palette) = &self.palette else {
            return;
        };
        let latest_time = match self.latest_time.map(UnixMs::as_u64) {
            Some(time) => time,
            None => return,
        };
        let base_price = match self.anchor.effective_base_price(self.base_price) {
            Some(price) => price,
            None => return,
        };

        // Keep trade-profile fade params synchronized with the same window used for
        // instance building so overlay labels anchor to current geometry immediately.
        self.scene.params.set_trade_fade(w);

        // If we are interacting (debounced), keep overlays on the *same* y-binning
        let mut effective_window = *w;
        if matches!(self.rebuild_policy, view::RebuildPolicy::Debounced { .. }) {
            let heatmap_steps_per_y_bin: i64 = self.scene.params.steps_per_y_bin();

            if effective_window.steps_per_y_bin != heatmap_steps_per_y_bin {
                effective_window.steps_per_y_bin = heatmap_steps_per_y_bin;
                effective_window.y_bin_h_world =
                    effective_window.row_h * (heatmap_steps_per_y_bin as f32);
            }
        }

        let latest_depth =
            self.latest_levels.iter().copied().filter(|(p, _, _)| {
                *p >= effective_window.lowest && *p <= effective_window.highest
            });
        let built = self.instances.build_instances(
            &effective_window,
            &self.trades,
            latest_depth,
            base_price,
            self.step,
            self.depth_grid.y_anchor_price(),
            latest_time,
            self.anchor.scroll_ref_bucket(),
            palette,
            &self.config,
            &self.ticker_info.market_type(),
            self.indicators.config().volume_profile.as_ref(),
            self.indicators
                .config()
                .is_enabled(HeatmapIndicator::Volume),
        );

        let draw_list = built.draw_list();

        self.scene.set_circles(built.circles);
        self.scene.set_rectangles(built.rects);
        self.scene.set_draw_list(draw_list);
        self.canvas_invalidation.mark_overlay_scale_labels();
    }

    fn try_rebuild_instances(&mut self) {
        let Some(size) = self.viewport_size_px() else {
            return;
        };
        let Some(w) = self.compute_view_window(size) else {
            return;
        };

        self.rebuild_instances(&w);
    }

    fn rebuild_all(
        &mut self,
        w: ViewWindow,
        history: DepthHistoryView<'_>,
        recenter_target: Price,
    ) {
        let latest_time = match self.latest_time.map(UnixMs::as_u64) {
            Some(time) => time,
            None => return,
        };
        let base_price = match self.anchor.effective_base_price(self.base_price) {
            Some(price) => price,
            None => return,
        };

        let aggr_time: u64 = self.trades.interval.to_milliseconds();
        let market_type = self.ticker_info.market_type();
        let size_in_quote_ccy =
            exchange::unit::qty::volume_size_unit() == exchange::SizeUnit::Quote;
        let order_size_filter = self.config.order_size_filter.max(0.0);

        let prev_steps_per_y_bin: i64 = self.scene.params.steps_per_y_bin();
        let new_steps_per_y_bin: i64 = w.steps_per_y_bin.max(1);

        self.scene.params.set_steps_per_y_bin(new_steps_per_y_bin);

        // Consume one-shot rebuild directives.
        let force_from_policy = self.rebuild_policy.take_force_rebuild_from_historical();
        let force_full_rebuild = force_from_policy;

        let need_full_rebuild = self.depth_grid.should_full_rebuild(
            prev_steps_per_y_bin,
            new_steps_per_y_bin,
            recenter_target,
            self.step,
            force_full_rebuild,
        );

        let effective_latest = if self.anchor.is_paused() {
            self.anchor.effective_render_latest_time(latest_time).max(1)
        } else {
            latest_time.max(1)
        };

        let final_latest = if need_full_rebuild {
            self.depth_grid.ensure_layout(aggr_time);

            let (oldest, newest) = self
                .depth_grid
                .horizon_time_window_ms(effective_latest, aggr_time);

            let p = DepthProjection {
                start: UnixMs::new(oldest).floor_to(self.trades.interval),
                end: UnixMs::new(newest)
                    .floor_to(self.trades.interval)
                    .saturating_add(aggr_time - 1),
                ..self.projection()
            };
            let norm = view::norm_projection(
                self.projection(),
                &w,
                w.latest_vis.saturating_add(w.aggr_time),
            );
            self.depth_norm.peaks.reset(
                view::NormRange::new(&w, norm, market_type, order_size_filter),
                norm,
            );
            self.depth_grid.rebuild_from_historical(
                &mut self.depth_norm.peaks,
                norm,
                history,
                p,
                recenter_target,
                new_steps_per_y_bin,
                self.qty_scale,
                &market_type,
                size_in_quote_ccy,
                order_size_filter,
            );

            self.data_gen = self.data_gen.wrapping_add(1);

            newest
        } else {
            effective_latest
        };

        self.scene.sync_heatmap_texture(
            &self.depth_grid,
            base_price,
            self.step,
            self.qty_scale,
            final_latest,
            aggr_time,
            self.anchor.scroll_ref_bucket(),
        );

        self.scene
            .sync_heatmap_upload_from_grid(&mut self.depth_grid, need_full_rebuild);

        self.rebuild_instances(&w);
    }

    /// If the y-binning (steps_per_y_bin) would change, we must rebuild the heatmap texture.
    fn force_rebuild_if_ybin_changed(&mut self) {
        if matches!(self.rebuild_policy, view::RebuildPolicy::Debounced { .. }) {
            return;
        }

        let Some(viewport_size) = self.viewport_size_px() else {
            return;
        };
        let Some(w) = self.compute_view_window(viewport_size) else {
            return;
        };

        let cur_steps_per_y_bin: i64 = self.scene.params.steps_per_y_bin();
        if w.steps_per_y_bin != cur_steps_per_y_bin {
            self.rebuild_policy = self.rebuild_policy.promote_to_immediate();
        }
    }

    fn viewport_size_px(&self) -> Option<iced::Size<f32>> {
        self.viewport.map(|r| r.size())
    }

    fn invalidate_with_view_window(
        &mut self,
        now_i: Instant,
        aggr_time: u64,
        w: &ViewWindow,
        history: DepthHistoryView<'_>,
    ) {
        let latest_time = match self.latest_time.map(UnixMs::as_u64) {
            Some(time) => time,
            None => return,
        };
        let base_price = match self.anchor.effective_base_price(self.base_price) {
            Some(price) => price,
            None => return,
        };

        self.scene.params.set_trade_fade(w);
        let Some(recenter_target) = self.scene.price_at_center(base_price, self.step) else {
            return;
        };
        if !self.scene.has_depth_upload()
            || self.depth_grid.should_recenter(recenter_target, self.step)
        {
            self.rebuild_policy = self
                .rebuild_policy
                .request_rebuild_from_historical()
                .promote_to_immediate();
        }

        let aggr_time = aggr_time.max(1);
        let render_latest_time_eff = self.anchor.effective_render_latest_time(latest_time);
        let render_bucket: i64 = (render_latest_time_eff / aggr_time) as i64;

        let (scroll_ref_bucket, origin_x) = self.anchor.sync_scroll_ref_and_origin_x(render_bucket);

        let latest_time_for_heatmap = if self.anchor.is_paused() {
            render_latest_time_eff
        } else {
            latest_time
        };

        self.scene.params.set_origin_x(origin_x);
        self.scene.sync_heatmap_texture(
            &self.depth_grid,
            base_price,
            self.step,
            self.qty_scale,
            latest_time_for_heatmap,
            aggr_time,
            scroll_ref_bucket,
        );

        let (do_overlays, do_full, next_policy) =
            self.rebuild_policy.decide(now_i, REBUILD_DEBOUNCE_MS);

        if do_overlays {
            self.rebuild_instances(w);
        }
        if do_full {
            self.rebuild_all(*w, history, recenter_target);
        }

        self.scene
            .sync_heatmap_upload_from_grid(&mut self.depth_grid, false);

        self.rebuild_policy = next_policy;

        self.update_depth_norm_and_params(*w, now_i, history);
    }

    fn update_depth_norm_and_params(
        &mut self,
        w: ViewWindow,
        now_i: Instant,
        history: DepthHistoryView<'_>,
    ) {
        let latest_incl = w.latest_vis.saturating_add(w.aggr_time);
        let is_interacting = matches!(self.rebuild_policy, view::RebuildPolicy::Debounced { .. });

        let norm_gen = if is_interacting || self.anchor.is_paused() {
            self.data_gen
        } else {
            latest_incl / w.aggr_time.max(1)
        };

        let denom = self.depth_norm.compute_throttled(
            history,
            self.projection(),
            &w,
            latest_incl,
            self.step,
            &self.ticker_info.market_type(),
            self.config.order_size_filter.max(0.0),
            norm_gen,
            now_i,
            is_interacting,
        );

        self.scene.params.set_depth_denom(denom);
    }

    /// Resume paused mode immediately if x=0 becomes visible due user input (pan/zoom/reset).
    /// Returns whether a Paused -> Live transition happened.
    fn try_resume_if_x0_visible(&mut self) -> bool {
        if !self.anchor.is_paused() {
            return false;
        }

        let Some(viewport_size) = self.viewport_size_px() else {
            return false;
        };

        if !self.scene.profile_start_visible_x0(viewport_size) {
            return false;
        }

        let resumed = self.anchor.resume_to_live();
        if resumed {
            let (frame_time, _) = self.clock.time_at(Instant::now());
            self.anchor
                .snap_live_timing(frame_time, self.trades.interval.to_milliseconds());
            self.refresh_y_axis_gutter();
            self.canvas_invalidation.mark_all();

            self.rebuild_policy = self
                .rebuild_policy
                .request_rebuild_from_historical()
                .promote_to_immediate();
        }

        resumed
    }

    fn update_live_ring_and_scene(&mut self, depth: &Depth, rounded_t: u64, is_interacting: bool) {
        let Some(base_price) = self.base_price else {
            return;
        };

        let steps_per_y_bin: i64 = self.scene.params.steps_per_y_bin();

        let recenter_target = if is_interacting {
            self.depth_grid.y_anchor_price().unwrap_or(base_price)
        } else {
            self.scene
                .price_at_center(base_price, self.step)
                .or_else(|| self.depth_grid.y_anchor_price())
                .unwrap_or(base_price)
        };

        // If live ingest is about to recenter, schedule a forced rebuild-from-historical
        if self.depth_grid.should_recenter(recenter_target, self.step) {
            self.rebuild_policy = self
                .rebuild_policy
                .request_rebuild_from_historical()
                .promote_to_immediate();
        }

        self.depth_grid.ingest_snapshot(
            depth,
            rounded_t,
            self.step,
            self.qty_scale,
            recenter_target,
            steps_per_y_bin,
            &self.ticker_info.market_type(),
            exchange::unit::qty::volume_size_unit() == exchange::SizeUnit::Quote,
            self.config.order_size_filter.max(0.0),
        );
    }

    /// Apply follow-transition side effects after anchor timing/auto-follow has been updated.
    fn auto_update_anchor(&mut self, state_change: view::FollowStateChange) {
        if state_change == view::FollowStateChange::Unchanged {
            return;
        }

        self.refresh_y_axis_gutter();
        self.canvas_invalidation.mark_all();
        self.rebuild_policy = self.rebuild_policy.promote_to_immediate();

        if state_change == view::FollowStateChange::ResumedToLive {
            self.rebuild_policy = self
                .rebuild_policy
                .request_rebuild_from_historical()
                .promote_to_immediate();
        }
    }

    fn refresh_y_axis_gutter(&mut self) {
        self.y_axis_gutter = AxisYLabelCanvas::width(
            self.anchor.effective_base_price(self.base_price),
            self.ticker_info.min_ticksize,
        )
        .unwrap_or(DEFAULT_Y_AXIS_GUTTER);
    }
}
