use crate::widget::chart::heatmap::scene::{
    camera::Camera,
    cell::{Cell, MIN_CELL_PX},
};
use data::store::{DepthHistoryView, DepthProjection};
use exchange::adapter::MarketKind;
use exchange::unit::{Price, PriceStep};
use exchange::{UnixMs, depth::Depth, unit::Qty};

#[derive(Clone, Copy)]
pub struct TimeView<'a> {
    pub camera: &'a Camera,
    pub reference_bucket: i64,
    pub interval_ms: u64,
    pub column_px: f32,
    pub origin: f32,
}

impl TimeView<'_> {
    pub fn screen_x(self, time: UnixMs, width: f32) -> f32 {
        let bucket = (time.as_u64() / self.interval_ms.max(1)) as i64;
        self.camera.chart_to_screen_x(self.chart_x(bucket), width)
    }

    pub fn chart_x(self, bucket: i64) -> f32 {
        ((bucket - self.reference_bucket) as f32 - self.origin) * self.column_px
    }

    pub fn bucket_at_chart_x(self, x: f32) -> i64 {
        let relative = (x / self.column_px.max(f32::EPSILON) + self.origin).round();
        self.reference_bucket.saturating_add(relative as i64)
    }

    pub fn bucket_at_x(self, x: f32, width: f32) -> u64 {
        self.bucket_at_chart_x(self.camera.screen_to_chart_x(x, width))
            .max(0) as u64
    }

    pub fn time_at_x(self, x: f32, width: f32) -> UnixMs {
        UnixMs::new(self.bucket_at_x(x, width).saturating_mul(self.interval_ms))
    }

    fn label_phase(self) -> f64 {
        if self.origin.is_finite() {
            f64::from(self.origin).clamp(0.0, 0.999_999)
        } else {
            0.0
        }
    }

    pub fn label_x(self, bucket: i64, width: f32) -> f32 {
        let x = ((bucket - self.reference_bucket) as f64 - self.label_phase())
            * f64::from(self.column_px);
        self.camera.chart_to_screen_x(x as f32, width)
    }

    pub fn label_bounds(self, width: f32, margin: f32) -> (i64, i64) {
        const EPS: f64 = 1e-9;
        let (left, right) = self.camera.x_px_bounds(width);
        let inv = 1.0 / f64::from(self.column_px).max(1e-18);
        let start = (f64::from(left) - f64::from(margin)) * inv + self.label_phase();
        let end = (f64::from(right) + f64::from(margin)) * inv + self.label_phase();
        (
            self.reference_bucket
                .saturating_add((start + EPS).floor() as i64),
            self.reference_bucket
                .saturating_add((end - EPS).ceil() as i64),
        )
    }
}

#[derive(Clone, Copy)]
pub struct PriceView<'a> {
    pub camera: &'a Camera,
    pub base: Price,
    pub step: PriceStep,
    pub row_h: f32,
}

impl PriceView<'_> {
    pub fn center_price(self) -> Option<Price> {
        let y = self.camera.offset_px[1];
        if !y.is_finite() {
            return Some(self.base);
        }
        self.base
            .checked_add_steps((-y / self.row_h).round() as i64, self.step)
    }

    fn step_at_y(self, y: f32, height: f32) -> f32 {
        -self.camera.screen_to_chart_y(y, height) / self.row_h - 0.5
    }

    pub fn cursor_step(self, y: f32, height: f32) -> i64 {
        self.step_at_y(y, height).round() as i64
    }

    pub fn price_at_y(self, y: f32, height: f32) -> Option<Price> {
        self.base
            .checked_add_steps(self.cursor_step(y, height), self.step)
    }

    pub fn screen_y(self, offset: i64, height: f32) -> f32 {
        self.camera
            .chart_to_screen_y(-((offset as f32 + 0.5) * self.row_h), height)
    }

    pub fn linked_row(self, price: Price, height: f32) -> Option<(i64, f32)> {
        let offset = price.saturating_sub(self.base).round_to_step(self.step);
        let step = offset.units.checked_div(self.step.units)?;
        let y = self.screen_y(step, height);
        (0.0..=height).contains(&y).then_some((step, y))
    }

    pub fn label_price(self, offset: i64) -> Price {
        self.base
            .checked_add_steps(
                offset,
                PriceStep {
                    units: self.step.units.max(1),
                },
            )
            .unwrap_or_else(|| Price::from_units(if offset < 0 { i64::MIN } else { i64::MAX }))
    }

    pub fn label_bounds(self, height: f32) -> (Price, Price) {
        (
            self.label_price(self.step_at_y(height, height).floor() as i64),
            self.label_price(self.step_at_y(0.0, height).ceil() as i64),
        )
    }

    fn price_bounds(self, top: f32, bottom: f32) -> Option<(Price, Price)> {
        Some((
            self.base
                .checked_add_steps((-bottom / self.row_h).floor() as i64, self.step)?,
            self.base
                .checked_add_steps((-top / self.row_h).ceil() as i64, self.step)?,
        ))
    }
}

use iced::time::{Duration, Instant};

/// Throttle depth denom recompute while interacting (keeps zoom smooth)
const NORM_RECOMPUTE_THROTTLE_MS: u64 = 100;
const DEPTH_PROFILE_RIGHT_PAD_PX: f32 = 8.0;

#[derive(Default, Debug, Clone, Copy)]
pub struct Anchor {
    scroll_ref_bucket: i64,
    render_latest_time: u64,
    x_phase_bucket: f32,
    follow: Follow,
}

#[derive(Default, Debug, Clone, Copy)]
enum Follow {
    #[default]
    Live,
    Paused {
        frozen_base_price: Option<Price>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowStateChange {
    Unchanged,
    PausedFromLive,
    ResumedToLive,
}

impl Anchor {
    pub fn is_paused(&self) -> bool {
        matches!(self.follow, Follow::Paused { .. })
    }

    pub fn scroll_ref_bucket(&self) -> i64 {
        self.scroll_ref_bucket
    }

    pub fn set_scroll_ref_bucket_if_zero(&mut self, v: i64) {
        if self.scroll_ref_bucket == 0 {
            self.scroll_ref_bucket = v;
        }
    }

    pub fn render_latest_time(&self) -> u64 {
        self.render_latest_time
    }

    pub fn x_phase_bucket(&self) -> f32 {
        self.x_phase_bucket
    }

    fn align_to(&mut self, time: u64, interval: u64) {
        let interval = interval.max(1);
        self.render_latest_time = time / interval * interval;
        self.scroll_ref_bucket = (time / interval) as i64;
        self.x_phase_bucket = (time % interval) as f32 / interval as f32;
    }

    pub fn change_basis(&mut self, old_ms: u64, new_ms: u64, step: PriceStep) {
        let time = self
            .render_latest_time
            .saturating_add((self.x_phase_bucket * old_ms as f32).round() as u64);
        self.align_to(time, new_ms);
        if let Follow::Paused { frozen_base_price } = &mut self.follow {
            *frozen_base_price = frozen_base_price.map(|price| price.round_to_step(step));
        }
    }

    /// Render time used for view/overlay computations.
    /// While paused, clamp to the latest bucket we actually have data for to avoid "future" drift.
    pub fn effective_render_latest_time(&self, latest_time: u64) -> u64 {
        let render_latest_time = self.render_latest_time();
        if self.is_paused() && render_latest_time > 0 && latest_time > 0 {
            render_latest_time.min(latest_time)
        } else {
            render_latest_time
        }
    }

    /// Base price used for rendering.
    /// While paused, use the frozen base-price snapshot.
    pub fn effective_base_price(&self, live_base_price: Option<Price>) -> Option<Price> {
        match self.follow {
            Follow::Live => live_base_price,
            Follow::Paused { frozen_base_price } => frozen_base_price,
        }
    }

    /// Advance live timing, apply x=0 auto-follow, and if we resumed this frame,
    /// immediately align Live timing to the current bucket/phase.
    pub fn tick_live_and_auto_follow(
        &mut self,
        frame_time: Duration,
        aggr_time: u64,
        x0_visible: bool,
        current_base_price: Option<Price>,
        clock_jumped: bool,
    ) -> FollowStateChange {
        if self.is_paused() {
            return if x0_visible {
                self.resume_to_live(frame_time, aggr_time)
            } else {
                FollowStateChange::Unchanged
            };
        }

        let interval = aggr_time.max(1);
        let millis = frame_time.as_millis() as u64;
        let bucket = millis / interval;
        let start = bucket * interval;
        if clock_jumped {
            self.scroll_ref_bucket = bucket as i64;
            self.render_latest_time = start;
        } else {
            self.render_latest_time = self.render_latest_time.max(start);
        }
        let phase = frame_time.saturating_sub(Duration::from_millis(self.render_latest_time));
        self.x_phase_bucket =
            (phase.as_secs_f32() * 1000.0 / interval as f32).clamp(0.0, 0.999_999);

        if x0_visible {
            return FollowStateChange::Unchanged;
        }
        self.follow = Follow::Paused {
            frozen_base_price: current_base_price,
        };
        FollowStateChange::PausedFromLive
    }

    pub fn resume_to_live(&mut self, frame_time: Duration, interval: u64) -> FollowStateChange {
        if !self.is_paused() {
            return FollowStateChange::Unchanged;
        }
        self.follow = Follow::Live;
        self.align_to(frame_time.as_millis() as u64, interval);
        FollowStateChange::ResumedToLive
    }

    /// Ensure scroll_ref_bucket is initialized and compute origin.x (bucket delta + phase).
    /// Returns (scroll_ref_bucket, origin_x).
    pub fn sync_scroll_ref_and_origin_x(&mut self, render_bucket: i64) -> (i64, f32) {
        self.set_scroll_ref_bucket_if_zero(render_bucket);
        let scroll_ref_bucket = self.scroll_ref_bucket();

        let delta_buckets: i64 = render_bucket - scroll_ref_bucket;
        let origin_x: f32 = (delta_buckets as f32) + self.x_phase_bucket();

        (scroll_ref_bucket, origin_x)
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub enum RebuildPolicy {
    /// Full rebuild should run immediately
    Immediate { from_history: bool },
    /// Full rebuild should run once interaction settles
    Debounced {
        last_input: Instant,
        from_history: bool,
    },
    /// No pending rebuild requested.
    #[default]
    Idle,
}

impl RebuildPolicy {
    pub fn immediate() -> Self {
        Self::Idle.promote_to_immediate()
    }

    fn requires_history(self) -> bool {
        match self {
            Self::Idle => false,
            Self::Immediate { from_history } | Self::Debounced { from_history, .. } => from_history,
        }
    }

    pub fn promote_to_immediate(self) -> Self {
        Self::Immediate {
            from_history: self.requires_history(),
        }
    }

    pub fn request_rebuild_from_historical(self) -> Self {
        match self {
            Self::Debounced { last_input, .. } => Self::Debounced {
                last_input,
                from_history: true,
            },
            _ => Self::Immediate { from_history: true },
        }
    }

    pub fn take_force_rebuild_from_historical(&mut self) -> bool {
        match self {
            Self::Idle => false,
            Self::Immediate { from_history } | Self::Debounced { from_history, .. } => {
                std::mem::take(from_history)
            }
        }
    }

    pub fn mark_input(self, now: Instant) -> Self {
        Self::Debounced {
            last_input: now,
            from_history: self.requires_history(),
        }
    }

    pub fn is_interacting(self) -> bool {
        matches!(self, Self::Debounced { .. })
    }

    #[inline]
    pub fn full_rebuild_due(self, now: Instant, debounce_ms: u64) -> bool {
        match self {
            Self::Immediate { .. } => true,
            Self::Idle => false,
            Self::Debounced { last_input, .. } => {
                now.saturating_duration_since(last_input) >= Duration::from_millis(debounce_ms)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FrameClock {
    origin: Instant,
    origin_time: Duration,
}

impl FrameClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
            origin_time: Duration::from_millis(UnixMs::now().as_u64()),
        }
    }

    pub fn time_at(&mut self, frame: Instant) -> (Duration, bool) {
        let estimated = self.origin_time + frame.saturating_duration_since(self.origin);
        let now = Instant::now();
        let wall = Duration::from_millis(UnixMs::now().as_u64());
        let estimated_now = self.origin_time + now.saturating_duration_since(self.origin);
        if estimated_now.abs_diff(wall) > Duration::from_secs(2) {
            self.origin = now;
            self.origin_time = wall;
            (
                wall.saturating_sub(now.saturating_duration_since(frame)),
                true,
            )
        } else {
            (estimated, false)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ViewConfig {
    // Overlays
    pub depth_profile_col_width_px: f32,
    pub volume_strip_height_pct: f32,
    pub volume_profile_width_pct: f32,

    // Y downsampling
    pub max_steps_per_y_bin: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct OverlayGeometryConfig {
    pub depth_profile_col_width_px: f32,
    pub volume_strip_height_pct: f32,
    pub volume_profile_width_pct: f32,
}

impl ViewConfig {
    fn overlay_geometry_config(&self) -> OverlayGeometryConfig {
        OverlayGeometryConfig {
            depth_profile_col_width_px: self.depth_profile_col_width_px,
            volume_strip_height_pct: self.volume_strip_height_pct,
            volume_profile_width_pct: self.volume_profile_width_pct,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OverlayGeometry {
    pub left_edge_px: f32,
    pub right_edge_px: f32,
    pub top_edge_px: f32,
    pub bottom_edge_px: f32,

    pub depth_profile_max_width_px: f32,
    pub volume_profile_max_width_px: f32,
    pub volume_strip_height_px: f32,
}

impl OverlayGeometry {
    pub fn compute(
        camera: &Camera,
        viewport_px: iced::Size,
        cfg: OverlayGeometryConfig,
    ) -> Option<Self> {
        let [vw_px, vh_px] = viewport_px.into();

        if !vw_px.is_finite() || vw_px <= 1.0 || !vh_px.is_finite() || vh_px <= 1.0 {
            return None;
        }

        let (left_edge_px, right_edge_px) = camera.x_px_bounds(vw_px);

        let y_center = camera.offset_px[1];
        let half_h_px = vh_px * 0.5;
        let top_edge_px = y_center - half_h_px;
        let bottom_edge_px = y_center + half_h_px;

        let visible_space_right_of_zero_px = right_edge_px.max(0.0);

        let depth_profile_max_width_px = {
            let desired_profile_w_px = cfg.depth_profile_col_width_px.max(0.0);

            if desired_profile_w_px > visible_space_right_of_zero_px {
                let pad_px = DEPTH_PROFILE_RIGHT_PAD_PX;
                (visible_space_right_of_zero_px - pad_px).max(0.0)
            } else {
                desired_profile_w_px
            }
        };

        let volume_profile_width_pct = if cfg.volume_profile_width_pct.is_finite() {
            cfg.volume_profile_width_pct.max(0.0)
        } else {
            0.0
        };

        let volume_strip_height_pct = if cfg.volume_strip_height_pct.is_finite() {
            cfg.volume_strip_height_pct.max(0.0)
        } else {
            0.0
        };

        Some(Self {
            left_edge_px,
            right_edge_px,
            top_edge_px,
            bottom_edge_px,
            depth_profile_max_width_px,
            volume_profile_max_width_px: (vw_px * volume_profile_width_pct).max(0.0),
            volume_strip_height_px: (vh_px * volume_strip_height_pct).max(0.0),
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ViewInputs {
    pub aggr_time: u64,
    pub latest_time_data: u64,
    pub latest_time_render: u64,

    pub base_price: Price,
    pub step: PriceStep,

    pub cell: Cell,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewWindow {
    // Derived time window (padded; used for building buffers/textures safely)
    pub aggr_time: u64,
    pub earliest: u64,
    pub latest_vis: u64,

    // Derived price window
    pub lowest: Price,
    pub highest: Price,
    pub row_h: f32,
    pub column_width_px: f32,

    // Overlays
    pub volume_profile_max_width: f32,
    pub depth_profile_max_width: f32,
    pub volume_area_max_height: f32,
    pub volume_area_bottom_y: f32,

    // Chart x bounds
    pub left_edge_px: f32,

    // Y downsampling
    pub steps_per_y_bin: i64,
    pub y_bin_h_px: f32,
}

impl ViewWindow {
    pub fn compute(
        cfg: ViewConfig,
        camera: &Camera,
        viewport_px: iced::Size,
        input: ViewInputs,
    ) -> Option<Self> {
        if input.aggr_time == 0 || input.latest_time_data == 0 {
            return None;
        }

        let overlay = OverlayGeometry::compute(camera, viewport_px, cfg.overlay_geometry_config())?;

        // chart x-range visible (plus margins)
        let x_max = overlay.right_edge_px;
        let x_min = overlay.left_edge_px;

        let col_w_px = input.cell.width_px();

        // Strict buckets (what is actually visible)
        let bucket_min_strict = (x_min / col_w_px).floor() as i64;
        let bucket_max_strict = (x_max / col_w_px).ceil() as i64;

        // Padded buckets (used for building content without edge artifacts)
        let bucket_min = bucket_min_strict.saturating_sub(2);
        let bucket_max = bucket_max_strict.saturating_add(2);

        // chart y-range visible
        let y_min = overlay.top_edge_px;
        let y_max = overlay.bottom_edge_px;

        // time range derived from buckets
        let latest_time_for_view: u64 = input.latest_time_render.max(input.latest_time_data);

        let clamp_bucket_time = |bucket: i64| -> u64 {
            if bucket >= 0 {
                latest_time_for_view
            } else {
                latest_time_for_view
                    .saturating_sub(bucket.unsigned_abs().saturating_mul(input.aggr_time))
            }
        };

        let earliest = clamp_bucket_time(bucket_min);
        let latest_vis = clamp_bucket_time(bucket_max);

        if earliest >= latest_vis {
            return None;
        }

        let row_h = input.cell.height_px();

        let prices = PriceView {
            camera,
            base: input.base_price,
            step: input.step,
            row_h,
        };
        let (lowest, highest) = prices.price_bounds(y_min, y_max)?;

        // y-downsampling
        let px_per_step = row_h;
        let mut steps_per_y_bin: i64 = 1;
        if px_per_step.is_finite() && px_per_step > 0.0 {
            steps_per_y_bin = (MIN_CELL_PX / px_per_step).ceil() as i64;
            steps_per_y_bin = steps_per_y_bin.clamp(1, cfg.max_steps_per_y_bin.max(1));
        }
        let y_bin_h_px = row_h * steps_per_y_bin as f32;

        Some(ViewWindow {
            aggr_time: input.aggr_time,
            earliest,
            latest_vis,
            lowest,
            highest,
            row_h,
            column_width_px: col_w_px,
            volume_profile_max_width: overlay.volume_profile_max_width_px,
            depth_profile_max_width: overlay.depth_profile_max_width_px,
            volume_area_max_height: overlay.volume_strip_height_px,
            volume_area_bottom_y: overlay.bottom_edge_px,
            left_edge_px: overlay.left_edge_px,
            steps_per_y_bin,
            y_bin_h_px,
        })
    }

    fn y_bin_for_price_against_anchor(
        &self,
        price: Price,
        anchor_price: Price,
        step_units: i64,
        steps_per: i64,
    ) -> i64 {
        let delta_units = price.saturating_sub(anchor_price).units;

        let dy_steps: i64 = delta_units.div_euclid(step_units);
        dy_steps / steps_per
    }

    /// Texture-aligned mapping: price -> y-bin in the same relative frame used by heatmap texture.
    pub fn y_bin_for_price_texture_aligned(
        &self,
        price: Price,
        base_price: Price,
        step: PriceStep,
        y_anchor: Option<Price>,
    ) -> i64 {
        let step_units = step.units.max(1);
        let steps_per = self.steps_per_y_bin.max(1);

        if let Some(anchor_price) = y_anchor {
            let price_vs_anchor =
                self.y_bin_for_price_against_anchor(price, anchor_price, step_units, steps_per);
            let base_vs_anchor = self.y_bin_for_price_against_anchor(
                base_price,
                anchor_price,
                step_units,
                steps_per,
            );

            return price_vs_anchor.saturating_sub(base_vs_anchor);
        }

        self.y_bin_for_price_against_anchor(price, base_price, step_units, steps_per)
    }

    /// Shader-consistent y-center for a y-bin (center of the bin).
    pub fn y_center_for_bin(&self, y_bin: i64) -> f32 {
        -((y_bin as f32 + 0.5) * self.y_bin_h_px)
    }

    /// Texture-aligned convenience: price -> y-center in chart coordinates.
    pub fn y_center_for_price_texture_aligned(
        &self,
        price: Price,
        base_price: Price,
        step: PriceStep,
        y_anchor: Option<Price>,
    ) -> f32 {
        let yb = self.y_bin_for_price_texture_aligned(price, base_price, step, y_anchor);
        self.y_center_for_bin(yb)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NormKey {
    start_bucket: i64,
    end_bucket_excl: i64,
    y0_bin: i64,
    y1_bin: i64,
    order_filter_bits: u32,
}

pub fn passes_filter(market: MarketKind, quote: bool, filter: f32, price: Price, qty: Qty) -> bool {
    filter <= 0. || market.qty_in_quote_value(qty, price, quote) as f32 > filter
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DepthFilter {
    pub(super) quote: bool,
    pub(super) minimum: f32,
}

impl DepthFilter {
    pub fn new(minimum: f32) -> Self {
        Self {
            quote: exchange::unit::qty::volume_size_unit() == exchange::SizeUnit::Quote,
            minimum: minimum.max(0.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormRange {
    low: Price,
    high: Price,
    pub(super) market: MarketKind,
    pub(super) filter: DepthFilter,
    step: PriceStep,
    interval: exchange::Timeframe,
}

impl NormRange {
    pub fn new(
        w: &ViewWindow,
        p: DepthProjection,
        market: MarketKind,
        filter: DepthFilter,
    ) -> Self {
        Self {
            low: w.lowest,
            high: w.highest,
            market,
            filter,
            step: p.step,
            interval: p.interval,
        }
    }

    pub(super) fn include_in(self, (low, high): (Price, Price)) -> (Price, Price) {
        (low.min(self.low), high.max(self.high))
    }

    fn accepts(self, price: Price, qty: Qty) -> bool {
        passes_filter(
            self.market,
            self.filter.quote,
            self.filter.minimum,
            price,
            qty,
        )
    }

    fn peak(self, book: &Depth) -> Qty {
        let mut max = Qty::ZERO;
        for side in [&book.bids, &book.asks] {
            for (&price, &qty) in side.range(self.low..=self.high) {
                if qty > max && self.accepts(price, qty) {
                    max = qty;
                }
            }
        }
        max
    }
}

#[derive(Debug, Default)]
pub struct Peaks {
    range: Option<NormRange>,
    coverage: Option<(UnixMs, UnixMs)>,
    // Bucket start -> final observation time and exact filtered quantity.
    values: std::collections::BTreeMap<UnixMs, (UnixMs, Qty)>,
}

impl Peaks {
    pub fn reset(&mut self, r: NormRange, p: DepthProjection) {
        self.range = Some(r);
        self.coverage = Some((p.start, p.end));
        self.values.clear();
    }

    pub fn resume(&mut self, range: NormRange, p: DepthProjection) -> Option<UnixMs> {
        if let Some((start, end)) = self.coverage
            && self.range == Some(range)
            && start <= p.start
            && end >= p.start
        {
            return (end < p.end).then(|| end.floor_to(p.interval));
        }
        self.reset(range, p);
        Some(p.start)
    }

    pub fn extend_through(&mut self, time: UnixMs) {
        if let Some((_, end)) = &mut self.coverage {
            *end = (*end).max(time);
        }
    }

    pub fn record(&mut self, time: UnixMs, book: &Depth) {
        if let Some(r) = self.range {
            self.values
                .insert(time.floor_to(r.interval), (time, r.peak(book)));
        }
    }

    pub fn follows(&self, previous: Option<UnixMs>) -> bool {
        self.coverage.is_some_and(|(_, end)| Some(end) == previous)
    }

    pub fn append(&mut self, time: UnixMs, levels: &[(Price, Qty, bool)]) {
        let (Some(r), Some((_, end))) = (self.range, self.coverage.as_mut()) else {
            return;
        };
        let mut peak = Qty::ZERO;
        for &(price, qty, _) in levels {
            if price >= r.low && price <= r.high && qty > peak && r.accepts(price, qty) {
                peak = qty;
            }
        }
        self.values.insert(time.floor_to(r.interval), (time, peak));
        *end = time;
    }

    pub fn trim(&mut self, oldest: UnixMs) {
        let (Some(r), Some((start, end))) = (self.range, self.coverage.as_mut()) else {
            return;
        };
        while self
            .values
            .first_key_value()
            .is_some_and(|(_, (t, _))| *t < oldest)
        {
            self.values.pop_first();
        }
        *start = (*start).max(oldest.floor_to(r.interval));
        if *start > *end {
            self.coverage = None;
        }
    }

    fn fill(&mut self, hist: DepthHistoryView<'_>, p: DepthProjection, r: NormRange) {
        hist.project_prices(p, r.low, r.high, |u, d| self.record(u.time, d));
    }

    fn query(&mut self, hist: DepthHistoryView<'_>, mut p: DepthProjection, r: NormRange) -> f32 {
        p.start = p.start.max(hist.oldest_time().floor_to(p.interval));
        if p.start > p.end {
            return 1.;
        }
        if let Some((start, end)) = self
            .coverage
            .filter(|&(a, b)| self.range == Some(r) && a <= p.end && b >= p.start)
        {
            if p.start < start {
                self.fill(
                    hist,
                    DepthProjection {
                        end: start.saturating_sub(1),
                        ..p
                    },
                    r,
                );
            }
            if p.end > end {
                self.fill(
                    hist,
                    DepthProjection {
                        start: end.saturating_add(1),
                        ..p
                    },
                    r,
                );
            }
            self.coverage = Some((start.min(p.start), end.max(p.end)));
        } else {
            self.reset(r, p);
            self.fill(hist, p, r);
        }
        // A historical viewport can end before the cached final update of its last bucket.
        let last = p.end.floor_to(p.interval);
        if self
            .values
            .get(&last)
            .is_some_and(|(time, _)| *time > p.end)
        {
            let mut peak = Qty::ZERO;
            hist.project_prices(
                DepthProjection { start: last, ..p },
                r.low,
                r.high,
                |_, book| peak = r.peak(book),
            );
            let prior = self
                .values
                .range(p.start..last)
                .map(|(_, (_, q))| *q)
                .max()
                .unwrap_or_default();
            return peak.max(prior).to_scale_or_one() as f32;
        }
        self.max(p)
    }

    fn max(&self, p: DepthProjection) -> f32 {
        if p.start > p.end {
            return 1.;
        }
        self.values
            .range(p.start..=p.end)
            .map(|(_, (_, q))| *q)
            .max()
            .unwrap_or_default()
            .to_scale_or_one() as f32
    }
}

#[derive(Debug)]
/// Cache for depth normalization denom (max qty) to avoid per-frame scans.
pub struct DepthNormCache {
    pub peaks: Peaks,
    computed_range: Option<NormRange>,
    key: Option<NormKey>,
    value: f32,
    generation: u64,
    last_recompute: Option<Instant>,
}

impl DepthNormCache {
    pub fn new() -> Self {
        Self {
            peaks: Peaks::default(),
            computed_range: None,
            key: None,
            value: 1.0,
            generation: 0,
            last_recompute: None,
        }
    }

    pub fn invalidate(&mut self) {
        self.key = None;
    }

    fn make_key(
        &self,
        w: &ViewWindow,
        latest_incl: u64,
        step: PriceStep,
        order_size_filter: f32,
    ) -> NormKey {
        let aggr = w.aggr_time.max(1);
        let start_bucket = (w.earliest / aggr) as i64;
        let end_bucket_excl = latest_incl.div_ceil(aggr) as i64;

        let step_units = step.units.max(1);
        let y_div = w.steps_per_y_bin.max(1);

        let mut y0_bin = (w.lowest.units / step_units).div_euclid(y_div);
        let mut y1_bin = (w.highest.units / step_units).div_euclid(y_div);
        if y0_bin > y1_bin {
            std::mem::swap(&mut y0_bin, &mut y1_bin);
        }

        NormKey {
            start_bucket,
            end_bucket_excl,
            y0_bin,
            y1_bin,
            order_filter_bits: order_size_filter.max(0.0).to_bits(),
        }
    }

    pub fn compute_throttled(
        &mut self,
        hist: DepthHistoryView<'_>,
        projection: DepthProjection,
        w: &ViewWindow,
        latest_incl: u64,
        step: PriceStep,
        market_type: &MarketKind,
        order_size_filter: f32,
        data_gen: u64,
        now: Instant,
        is_interacting: bool,
    ) -> f32 {
        let key = self.make_key(w, latest_incl, step, order_size_filter);
        let range = NormRange::new(
            w,
            projection,
            *market_type,
            DepthFilter::new(order_size_filter),
        );
        if self.computed_range != Some(range) {
            self.key = None;
        }
        let key_changed = self.key != Some(key);

        let throttle_ms = if is_interacting {
            NORM_RECOMPUTE_THROTTLE_MS
        } else {
            w.aggr_time.max(1)
        };

        let dt_ms = self
            .last_recompute
            .map(|last| now.saturating_duration_since(last).as_millis() as u64)
            .unwrap_or(u64::MAX);

        if !key_changed && dt_ms < throttle_ms {
            return self.value.max(1e-6);
        }

        self.last_recompute = Some(now);
        if self.key == Some(key) && self.generation == data_gen {
            return self.value.max(1e-6);
        }

        let p = norm_projection(projection, w, latest_incl);
        let max_qty = self.peaks.query(hist, p, range);
        self.computed_range = Some(range);
        self.key = Some(key);
        self.value = max_qty;
        self.generation = data_gen;

        max_qty
    }
}

pub fn norm_projection(
    projection: DepthProjection,
    w: &ViewWindow,
    latest: u64,
) -> DepthProjection {
    DepthProjection {
        start: UnixMs::new(w.earliest).floor_to(projection.interval),
        end: UnixMs::new(latest).min(projection.end),
        ..projection
    }
}
