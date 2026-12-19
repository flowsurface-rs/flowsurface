use crate::widget::chart::heatmap::scene::{
    camera::Camera,
    cell::{Cell, MIN_ROW_PX},
};
use data::store::{DepthHistoryView, DepthProjection};
use exchange::adapter::MarketKind;
use exchange::unit::{Price, PriceStep};
use exchange::{UnixMs, depth::Depth, unit::Qty};

#[derive(Clone, Copy)]
pub struct TimeView<'a> {
    pub camera: &'a Camera,
    pub latest_bucket: i64,
    pub interval_ms: u64,
    pub column_world: f32,
    pub phase: f32,
}

impl TimeView<'_> {
    pub fn screen_x(self, time: UnixMs, width: f32) -> f32 {
        let bucket = (time.as_u64() / self.interval_ms.max(1)) as i64;
        self.camera.world_to_screen_x(
            ((bucket - self.latest_bucket) as f32 - self.phase) * self.column_world,
            width,
        )
    }

    pub fn time_at_x(self, x: f32, width: f32) -> UnixMs {
        let world = self.camera.screen_to_world_x(x, width);
        let relative = (world / self.column_world.max(f32::EPSILON) + self.phase).round() as i64;
        UnixMs::new(
            (self.latest_bucket.saturating_add(relative).max(0) as u64)
                .saturating_mul(self.interval_ms),
        )
    }
}

use iced::time::{Duration, Instant};

/// Throttle depth denom recompute while interacting (keeps zoom smooth)
const NORM_RECOMPUTE_THROTTLE_MS: u64 = 100;
const DEPTH_PROFILE_RIGHT_PAD_PX: f32 = 8.0;

#[derive(Debug, Clone, Copy)]
pub enum Anchor {
    Live {
        scroll_ref_bucket: i64,
        render_latest_time: u64,
        x_phase_bucket: f32,
    },
    Paused {
        scroll_ref_bucket: i64,
        render_latest_time: u64,
        x_phase_bucket: f32,
        frozen_base_price: Option<Price>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowStateChange {
    Unchanged,
    PausedFromLive,
    ResumedToLive,
}

impl Default for Anchor {
    fn default() -> Self {
        Anchor::Live {
            scroll_ref_bucket: 0,
            render_latest_time: 0,
            x_phase_bucket: 0.0,
        }
    }
}

impl Anchor {
    pub fn is_paused(&self) -> bool {
        matches!(self, Anchor::Paused { .. })
    }

    pub fn scroll_ref_bucket(&self) -> i64 {
        match self {
            Anchor::Live {
                scroll_ref_bucket, ..
            } => *scroll_ref_bucket,
            Anchor::Paused {
                scroll_ref_bucket, ..
            } => *scroll_ref_bucket,
        }
    }

    pub fn set_scroll_ref_bucket_if_zero(&mut self, v: i64) {
        let slot = match self {
            Anchor::Live {
                scroll_ref_bucket, ..
            } => scroll_ref_bucket,
            Anchor::Paused {
                scroll_ref_bucket, ..
            } => scroll_ref_bucket,
        };
        if *slot == 0 {
            *slot = v;
        }
    }

    pub fn render_latest_time(&self) -> u64 {
        match self {
            Anchor::Live {
                render_latest_time, ..
            } => *render_latest_time,
            Anchor::Paused {
                render_latest_time, ..
            } => *render_latest_time,
        }
    }

    pub fn x_phase_bucket(&self) -> f32 {
        match self {
            Anchor::Live { x_phase_bucket, .. } => *x_phase_bucket,
            Anchor::Paused { x_phase_bucket, .. } => *x_phase_bucket,
        }
    }

    /// Update monotonic render time + phase while Live.
    pub fn update_live_timing(&mut self, bucketed_time: u64, phase_bucket: f32) {
        if let Anchor::Live {
            render_latest_time,
            x_phase_bucket,
            ..
        } = self
        {
            *render_latest_time = (*render_latest_time).max(bucketed_time);
            *x_phase_bucket = phase_bucket;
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
        match self {
            Anchor::Live { .. } => live_base_price,
            Anchor::Paused {
                frozen_base_price, ..
            } => *frozen_base_price,
        }
    }

    /// Updates anchor state based on x=0 visibility.
    /// Returns true if follow state changed.
    pub fn update_auto_follow(
        &mut self,
        x0_visible: bool,
        live_render_latest_time: u64,
        live_x_phase_bucket: f32,
        current_base_price: Option<Price>,
    ) -> bool {
        match self {
            Anchor::Live {
                scroll_ref_bucket,
                render_latest_time,
                x_phase_bucket,
                ..
            } => {
                if !x0_visible {
                    // Transition to Paused
                    *self = Anchor::Paused {
                        render_latest_time: live_render_latest_time.max(*render_latest_time),
                        x_phase_bucket: live_x_phase_bucket.max(*x_phase_bucket),
                        frozen_base_price: current_base_price,
                        scroll_ref_bucket: *scroll_ref_bucket,
                    };
                    true
                } else {
                    false
                }
            }
            Anchor::Paused {
                scroll_ref_bucket,
                render_latest_time,
                x_phase_bucket,
                ..
            } => {
                if x0_visible {
                    // Transition to Live
                    *self = Anchor::Live {
                        scroll_ref_bucket: *scroll_ref_bucket,
                        render_latest_time: *render_latest_time,
                        x_phase_bucket: *x_phase_bucket,
                    };

                    true
                } else {
                    false
                }
            }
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
        if clock_jumped {
            self.snap_live_timing(frame_time, aggr_time);
        }
        let (bucketed_time, render_latest_time, phase_bucket) =
            self.live_timing(frame_time, aggr_time);
        self.update_live_timing(bucketed_time, phase_bucket);

        let changed = self.update_auto_follow(
            x0_visible,
            render_latest_time,
            phase_bucket,
            current_base_price,
        );

        if !changed {
            return FollowStateChange::Unchanged;
        }

        let state_change = if self.is_paused() {
            FollowStateChange::PausedFromLive
        } else {
            FollowStateChange::ResumedToLive
        };

        if state_change == FollowStateChange::ResumedToLive {
            self.snap_live_timing(frame_time, aggr_time);
        }

        state_change
    }

    pub fn snap_live_timing(&mut self, frame_time: Duration, aggr_time: u64) {
        let aggr_time = aggr_time.max(1);
        let millis = frame_time.as_millis() as u64;
        if !self.is_paused() {
            *self = Anchor::Live {
                scroll_ref_bucket: (millis / aggr_time) as i64,
                render_latest_time: round_time_to_bucket(millis, aggr_time),
                x_phase_bucket: (millis % aggr_time) as f32 / aggr_time as f32,
            };
        }
    }

    /// Explicitly resume from paused state (used by pause/resume button).
    pub fn resume_to_live(&mut self) -> bool {
        match self {
            Anchor::Paused {
                scroll_ref_bucket,
                render_latest_time,
                x_phase_bucket,
                ..
            } => {
                *self = Anchor::Live {
                    scroll_ref_bucket: *scroll_ref_bucket,
                    render_latest_time: *render_latest_time,
                    x_phase_bucket: *x_phase_bucket,
                };

                true
            }
            Anchor::Live { .. } => false,
        }
    }

    /// Apply a new mid price update.
    /// Keep live base price updated regardless of pause state.
    pub fn apply_mid_price(&mut self, mid_rounded: Price, base_price: &mut Option<Price>) {
        let _ = self;
        *base_price = Some(mid_rounded);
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

    /// Computes "live" render timing from the frame timestamp
    ///
    /// Returns:
    /// - `bucketed`: exchange_now rounded down to bucket start
    /// - `live_render_latest_time`: monotonic render latest time while live (paused stays frozen)
    /// - `live_phase_bucket`: fractional phase within the current bucket [0, 1)
    fn live_timing(&self, frame_time: Duration, aggr_time: u64) -> (u64, u64, f32) {
        let aggr_time = aggr_time.max(1);
        let bucketed = round_time_to_bucket(frame_time.as_millis() as u64, aggr_time);

        let live_render_latest_time = match &self {
            Anchor::Live {
                render_latest_time, ..
            } => render_latest_time.max(&bucketed),
            Anchor::Paused {
                render_latest_time, ..
            } => render_latest_time,
        };

        let phase = frame_time.saturating_sub(Duration::from_millis(*live_render_latest_time));
        let live_phase_bucket =
            (phase.as_secs_f32() * 1000.0 / aggr_time as f32).clamp(0.0, 0.999_999);

        (bucketed, *live_render_latest_time, live_phase_bucket)
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub enum RebuildPolicy {
    /// Full rebuild should run immediately
    Immediate { force_rebuild_from_historical: bool },
    /// Full rebuild should run once interaction settles
    Debounced {
        last_input: Instant,
        force_rebuild_from_historical: bool,
    },
    /// No pending rebuild requested.
    #[default]
    Idle,
}

impl RebuildPolicy {
    #[inline]
    pub fn immediate() -> Self {
        RebuildPolicy::Immediate {
            force_rebuild_from_historical: false,
        }
    }

    /// Promote current policy to Immediate while preserving any pending "force from historical".
    #[inline]
    pub fn promote_to_immediate(self) -> Self {
        match self {
            RebuildPolicy::Idle => RebuildPolicy::immediate(),
            RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            } => RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            },
            RebuildPolicy::Debounced {
                force_rebuild_from_historical,
                ..
            } => RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            },
        }
    }

    /// Request that the next full rebuild is done by rebuilding from historical (one-shot).
    /// If currently Idle, this also schedules an Immediate rebuild.
    #[inline]
    pub fn request_rebuild_from_historical(self) -> Self {
        match self {
            RebuildPolicy::Idle => RebuildPolicy::Immediate {
                force_rebuild_from_historical: true,
            },
            RebuildPolicy::Immediate { .. } => RebuildPolicy::Immediate {
                force_rebuild_from_historical: true,
            },
            RebuildPolicy::Debounced { last_input, .. } => RebuildPolicy::Debounced {
                last_input,
                force_rebuild_from_historical: true,
            },
        }
    }

    /// Consume the one-shot directive (used by `rebuild_all()`).
    #[inline]
    pub fn take_force_rebuild_from_historical(&mut self) -> bool {
        match self {
            RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            } => std::mem::replace(force_rebuild_from_historical, false),
            RebuildPolicy::Debounced {
                force_rebuild_from_historical,
                ..
            } => std::mem::replace(force_rebuild_from_historical, false),
            RebuildPolicy::Idle => false,
        }
    }

    pub fn mark_input(self, now: Instant) -> Self {
        match self {
            RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            } => RebuildPolicy::Debounced {
                last_input: now,
                force_rebuild_from_historical,
            },
            RebuildPolicy::Debounced {
                force_rebuild_from_historical,
                ..
            } => RebuildPolicy::Debounced {
                last_input: now,
                force_rebuild_from_historical,
            },
            RebuildPolicy::Idle => RebuildPolicy::Debounced {
                last_input: now,
                force_rebuild_from_historical: false,
            },
        }
    }

    #[inline]
    pub fn decide(self, now: Instant, debounce_ms: u64) -> (bool, bool, RebuildPolicy) {
        match self {
            RebuildPolicy::Immediate { .. } => (false, true, RebuildPolicy::Idle),
            RebuildPolicy::Idle => (false, false, RebuildPolicy::Idle),
            RebuildPolicy::Debounced {
                last_input,
                force_rebuild_from_historical,
            } => {
                let due =
                    (now.saturating_duration_since(last_input).as_millis() as u64) >= debounce_ms;
                if due {
                    (true, true, RebuildPolicy::Idle)
                } else {
                    (
                        true,
                        false,
                        RebuildPolicy::Debounced {
                            last_input,
                            force_rebuild_from_historical,
                        },
                    )
                }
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
    pub left_edge_world: f32,
    pub right_edge_world: f32,
    pub top_edge_world: f32,
    pub bottom_edge_world: f32,

    pub depth_profile_max_width_world: f32,
    pub volume_profile_max_width_world: f32,
    pub volume_strip_height_world: f32,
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

        let cam_scale = camera.scale();
        if !cam_scale.is_finite() || cam_scale <= 0.0 {
            return None;
        }

        let right_edge_world = camera.right_edge(vw_px);
        let left_edge_world = right_edge_world - (vw_px / cam_scale);

        let y_center = camera.offset[1];
        let half_h_world = (vh_px / cam_scale) * 0.5;
        let top_edge_world = y_center - half_h_world;
        let bottom_edge_world = y_center + half_h_world;

        let visible_space_right_of_zero_world = right_edge_world.max(0.0);

        let depth_profile_max_width_world = {
            let desired_profile_w_world = cfg.depth_profile_col_width_px.max(0.0) / cam_scale;
            let visible_space_right_of_zero_world = visible_space_right_of_zero_world.max(0.0);

            if desired_profile_w_world > visible_space_right_of_zero_world {
                let pad_world = DEPTH_PROFILE_RIGHT_PAD_PX / cam_scale;
                (visible_space_right_of_zero_world - pad_world).max(0.0)
            } else {
                desired_profile_w_world
            }
        };

        let visible_w_world = vw_px / cam_scale;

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
            left_edge_world,
            right_edge_world,
            top_edge_world,
            bottom_edge_world,
            depth_profile_max_width_world,
            volume_profile_max_width_world: (visible_w_world * volume_profile_width_pct).max(0.0),
            volume_strip_height_world: ((vh_px * volume_strip_height_pct) / cam_scale).max(0.0),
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

#[derive(Debug, Clone, Copy)]
pub struct ViewWindow {
    // Derived time window (padded; used for building buffers/textures safely)
    pub aggr_time: u64,
    pub earliest: u64,
    pub latest_vis: u64,

    // Derived price window
    pub lowest: Price,
    pub highest: Price,
    pub row_h: f32,

    // Camera scale (world->px)
    pub cam_scale: f32,
    pub column_width_world: f32,

    // Overlays
    pub volume_profile_max_width: f32,
    pub depth_profile_max_width: f32,
    pub volume_area_max_height: f32,
    pub volume_area_bottom_y: f32,

    // World x bounds
    pub left_edge_world: f32,

    // Y downsampling
    pub steps_per_y_bin: i64,
    pub y_bin_h_world: f32,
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

        let cam_scale = camera.scale();

        let overlay = OverlayGeometry::compute(camera, viewport_px, cfg.overlay_geometry_config())?;

        // world x-range visible (plus margins)
        let x_max = overlay.right_edge_world;
        let x_min = overlay.left_edge_world;

        let col_w_world = input.cell.width_world();

        // Strict buckets (what is actually visible)
        let bucket_min_strict = (x_min / col_w_world).floor() as i64;
        let bucket_max_strict = (x_max / col_w_world).ceil() as i64;

        // Padded buckets (used for building content without edge artifacts)
        let bucket_min = bucket_min_strict.saturating_sub(2);
        let bucket_max = bucket_max_strict.saturating_add(2);

        // world y-range visible
        let y_min = overlay.top_edge_world;
        let y_max = overlay.bottom_edge_world;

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

        let row_h = input.cell.height_world();

        let min_steps = (-(y_max) / row_h).floor() as i64;
        let max_steps = (-(y_min) / row_h).ceil() as i64;

        let lowest = input.base_price.checked_add_steps(min_steps, input.step)?;
        let highest = input.base_price.checked_add_steps(max_steps, input.step)?;

        // y-downsampling
        let px_per_step = row_h * cam_scale;
        let mut steps_per_y_bin: i64 = 1;
        if px_per_step.is_finite() && px_per_step > 0.0 {
            steps_per_y_bin = (MIN_ROW_PX / px_per_step).ceil() as i64;
            steps_per_y_bin = steps_per_y_bin.clamp(1, cfg.max_steps_per_y_bin.max(1));
        }
        let y_bin_h_world = row_h * steps_per_y_bin as f32;

        Some(ViewWindow {
            aggr_time: input.aggr_time,
            earliest,
            latest_vis,
            lowest,
            highest,
            row_h,
            cam_scale,
            column_width_world: col_w_world,
            volume_profile_max_width: overlay.volume_profile_max_width_world,
            depth_profile_max_width: overlay.depth_profile_max_width_world,
            volume_area_max_height: overlay.volume_strip_height_world,
            volume_area_bottom_y: overlay.bottom_edge_world,
            left_edge_world: overlay.left_edge_world,
            steps_per_y_bin,
            y_bin_h_world,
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
        -((y_bin as f32 + 0.5) * self.y_bin_h_world)
    }

    /// Texture-aligned convenience: price -> y-center in world coordinates.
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

/// Round a millisecond timestamp down to the start of its aggregation bucket
pub fn round_time_to_bucket(t_ms: u64, aggr_time: u64) -> u64 {
    let aggr_time = aggr_time.max(1);
    (t_ms / aggr_time) * aggr_time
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
