use crate::connector::api::sparklines as api;
use crate::style::{AZERET_MONO, text_size};
use crate::widget::chart::legend_background_color;
use crate::widget::decorate::decorate;
use exchange::{
    Ticker,
    adapter::{MarketKind, Venue},
};
use iced::{
    Element, Length, Point, Rectangle, Renderer, Size, Subscription, Task, Theme, Vector,
    advanced::{Renderer as _, graphics::geometry::Renderer as _},
    mouse,
    widget::{Space, canvas, column, container, row, stack, text},
};
use rustc_hash::FxHashMap;
use std::time::{Duration, Instant};

use crate::connector::api::sparklines::unix_now_secs;
pub use crate::connector::api::sparklines::{MarketSparklines, SparklineSlice};

const SPARKLINES_CHECK_INTERVAL: u64 = 300;
const RETRY_COOLDOWN: Duration = Duration::from_secs(240);

const SPARKLINE_LINE_WIDTH: f32 = 1.25;
const SPARKLINE_PADDING: f32 = SPARKLINE_LINE_WIDTH * 0.5;
const SPARKLINE_AREA_ALPHA: f32 = 0.09;
const SPARKLINE_LINE_ALPHA: f32 = 0.21;
const SPARKLINE_DARK_OPACITY_SCALE: f32 = 1.0;
const SPARKLINE_LIGHT_OPACITY_SCALE: f32 = 2.0;

const EXPANDED_HEIGHT: f32 = 80.0;
const EXPANDED_LINE_WIDTH: f32 = 1.5;
const EXPANDED_PADDING: f32 = EXPANDED_LINE_WIDTH * 0.5;
const EXPANDED_AREA_ALPHA: f32 = 0.22;
const EXPANDED_LINE_ALPHA: f32 = 0.85;

#[derive(Debug, Clone)]
pub enum Message {
    Refresh,
    MarketLoaded(Venue, MarketKind, MarketSparklines, Option<i64>),
    MarketFailed(Venue, MarketKind, String),
}

struct CachedMarket {
    data: MarketSparklines,
    last_bucket: u64,
}

#[derive(Default)]
struct MarketEntry {
    cached: Option<CachedMarket>,
    in_flight: bool,
    last_attempt: Option<Instant>,
}

pub struct SparklineStore {
    http: reqwest::Client,
    markets: FxHashMap<(Venue, MarketKind), MarketEntry>,
    clock_offset_secs: i64,
    bg_caches: FxHashMap<Ticker, canvas::Cache>,
    expanded_cache: canvas::Cache,
    max_visible_rel_range: f32,
}

impl SparklineStore {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            markets: FxHashMap::default(),
            clock_offset_secs: 0,
            bg_caches: FxHashMap::default(),
            expanded_cache: canvas::Cache::default(),
            max_visible_rel_range: 0.0,
        }
    }

    pub fn sync_visible_window(&mut self, window_tickers: &[Ticker], max_rel_range: f32) {
        self.sync_bg_caches(window_tickers);

        if max_rel_range.to_bits() != self.max_visible_rel_range.to_bits() {
            self.max_visible_rel_range = max_rel_range;
            self.clear_bg_caches();
        }
    }

    fn sync_bg_caches(&mut self, window_tickers: &[Ticker]) {
        self.bg_caches
            .retain(|ticker, _| window_tickers.contains(ticker));
        for &ticker in window_tickers {
            self.bg_caches.entry(ticker).or_default();
        }
    }

    pub fn evict_caches(&mut self) {
        self.bg_caches.clear();
        self.expanded_cache.clear();
    }

    pub fn invalidate_caches(&mut self) {
        self.clear_bg_caches();
        self.expanded_cache.clear();
    }

    pub fn clear(&mut self) {
        self.markets.clear();
        self.evict_caches();
        self.max_visible_rel_range = 0.0;
    }

    fn clear_bg_caches(&mut self) {
        for cache in self.bg_caches.values() {
            cache.clear();
        }
    }

    pub fn clear_expanded_cache(&mut self) {
        self.expanded_cache.clear();
    }

    pub fn clear_ticker_cache(&mut self, ticker: &Ticker, is_expanded: bool) {
        if let Some(cache) = self.bg_caches.get(ticker) {
            cache.clear();
        }
        if is_expanded {
            self.expanded_cache.clear();
        }
    }

    fn clear_market_bg_caches(&self, venue: Venue, market: MarketKind) {
        for (ticker, cache) in &self.bg_caches {
            if ticker.exchange.venue() == venue && ticker.market_type() == market {
                cache.clear();
            }
        }
    }

    pub fn sync_time_buckets(&mut self) {
        let now_secs = self.now_secs();
        let mut stale_markets = Vec::new();

        for (&(venue, market), entry) in &mut self.markets {
            let Some(cached) = &mut entry.cached else {
                continue;
            };
            let bucket = cached.data.time_bucket(now_secs);
            if bucket != cached.last_bucket {
                cached.last_bucket = bucket;
                stale_markets.push((venue, market));
            }
        }

        if !stale_markets.is_empty() {
            for (venue, market) in stale_markets {
                self.clear_market_bg_caches(venue, market);
            }
            self.expanded_cache.clear();
        }
    }

    pub fn now_secs(&self) -> u64 {
        (unix_now_secs() as i64 + self.clock_offset_secs).max(0) as u64
    }

    pub fn subscription() -> Subscription<Message> {
        iced::time::every(Duration::from_secs(SPARKLINES_CHECK_INTERVAL)).map(|_| Message::Refresh)
    }

    pub fn fetch_stale(
        &mut self,
        targets: impl IntoIterator<Item = (Venue, MarketKind)>,
    ) -> Option<Task<Message>> {
        let now_secs = self.now_secs();
        let now = Instant::now();
        let to_fetch: Vec<_> = targets
            .into_iter()
            .filter(|key| {
                self.markets.get(key).is_none_or(|entry| {
                    !entry.in_flight
                        && !entry
                            .cached
                            .as_ref()
                            .is_some_and(|m| m.data.is_fresh(now_secs))
                        && entry
                            .last_attempt
                            .is_none_or(|at| now.duration_since(at) >= RETRY_COOLDOWN)
                })
            })
            .collect();

        if to_fetch.is_empty() {
            return None;
        }

        let tasks = to_fetch
            .into_iter()
            .map(|(venue, market)| {
                let entry = self.markets.entry((venue, market)).or_default();
                entry.in_flight = true;
                entry.last_attempt = Some(now);
                self.fetch_task(venue, market)
            })
            .collect::<Vec<_>>();

        Some(Task::batch(tasks))
    }

    pub fn update(
        &mut self,
        message: Message,
        selected: impl IntoIterator<Item = (Venue, MarketKind)>,
    ) -> Option<Task<Message>> {
        match message {
            Message::Refresh => self.fetch_stale(selected),
            Message::MarketLoaded(venue, market, data, offset) => {
                let entry = self.markets.entry((venue, market)).or_default();
                entry.in_flight = false;

                if entry
                    .cached
                    .as_ref()
                    .is_some_and(|c| c.data.updated_at() > data.updated_at())
                {
                    return None;
                }

                if let Some(offset) = offset {
                    self.clock_offset_secs = offset;
                }
                let now_secs = self.now_secs();
                let last_bucket = data.time_bucket(now_secs);
                let entry = self.markets.entry((venue, market)).or_default();
                entry.cached = Some(CachedMarket { data, last_bucket });
                self.clear_market_bg_caches(venue, market);
                self.expanded_cache.clear();
                None
            }
            Message::MarketFailed(venue, market, err) => {
                if let Some(entry) = self.markets.get_mut(&(venue, market)) {
                    entry.in_flight = false;
                }
                log::warn!("Sparklines fetch failed for {venue:?} {market:?}: {err}");
                None
            }
        }
    }

    pub fn visible_slice(&self, ticker: &Ticker, now_secs: u64) -> Option<SparklineSlice<'_>> {
        self.markets
            .get(&(ticker.exchange.venue(), ticker.market_type()))
            .and_then(|entry| entry.cached.as_ref())
            .and_then(|cached| cached.data.visible_slice(ticker.as_str(), now_secs))
    }

    fn fetch_task(&self, venue: Venue, market: MarketKind) -> Task<Message> {
        Task::perform(
            api::fetch_market(self.http.clone(), venue, market),
            move |result| match result {
                Ok((data, offset)) => Message::MarketLoaded(venue, market, data, offset),
                Err(err) => Message::MarketFailed(venue, market, err),
            },
        )
    }

    pub fn with_bg_sparkline<'a, M: 'a>(
        &'a self,
        ticker: &Ticker,
        slice: SparklineSlice<'a>,
        is_positive: bool,
        content: Element<'a, M>,
    ) -> Element<'a, M> {
        let y_scale = if self.max_visible_rel_range > 0.0 {
            (slice.rel_range / self.max_visible_rel_range)
                .clamp(0.0, 1.0)
                .sqrt()
        } else {
            0.0
        };
        let program = SparklineCanvas {
            slice,
            mode: SparklineMode::Background { y_scale },
            is_positive,
            cache: self.bg_caches.get(ticker),
        };
        decorate(content)
            .draw(
                move |_state: &(),
                      inner: &Element<'a, M>,
                      tree: &iced::advanced::widget::Tree,
                      renderer: &mut Renderer,
                      theme: &Theme,
                      style: &iced::advanced::renderer::Style,
                      layout: iced::advanced::Layout<'_>,
                      cursor: mouse::Cursor,
                      viewport: &Rectangle| {
                    let bounds = layout.bounds();
                    if bounds
                        .intersection(viewport)
                        .is_some_and(|c| c.width > 0.0 && c.height > 0.0)
                        && let Some(geometry) =
                            program.draw_geometry(renderer, theme, bounds.size())
                    {
                        renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| {
                            renderer.draw_geometry(geometry);
                        });
                    }
                    inner
                        .as_widget()
                        .draw(tree, renderer, theme, style, layout, cursor, viewport);
                },
            )
            .into()
    }

    pub fn canvas_expanded<'a, M: 'a>(
        &'a self,
        slice: SparklineSlice<'a>,
        is_positive: bool,
    ) -> Element<'a, M> {
        let window_label = format_window_label(slice.window_secs);
        let range_pcts = format_range_pcts(&slice);

        let chart_canvas = canvas(SparklineCanvas {
            slice,
            mode: SparklineMode::Expanded,
            is_positive,
            cache: Some(&self.expanded_cache),
        })
        .width(Length::Fill)
        .height(Length::Fill);

        let muted_label = |label: String, alpha: f32| {
            container(text(label).size(text_size::TINY).font(AZERET_MONO).style(
                move |theme: &Theme| {
                    iced::widget::text::Style {
                        color: Some(
                            theme
                                .extended_palette()
                                .background
                                .base
                                .text
                                .scale_alpha(alpha),
                        ),
                    }
                },
            ))
            .style(|theme: &Theme| iced::widget::container::Style {
                background: Some(legend_background_color(theme.extended_palette()).into()),
                ..Default::default()
            })
        };

        let mut top_row = row![
            muted_label(window_label, 0.55),
            Space::new().width(Length::Fill).height(Length::Shrink),
        ];
        let mut bottom_row = row![Space::new().width(Length::Fill).height(Length::Shrink)];

        if let Some((max_pct, min_pct)) = range_pcts {
            top_row = top_row.push(muted_label(max_pct, 0.75));
            bottom_row = bottom_row.push(muted_label(min_pct, 0.75));
        }

        let overlay = column![
            top_row,
            Space::new().width(Length::Shrink).height(Length::Fill),
            bottom_row,
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        container(
            stack![chart_canvas, overlay]
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fixed(EXPANDED_HEIGHT))
        .style(|theme: &Theme| {
            let palette = theme.extended_palette();
            iced::widget::container::Style {
                background: Some(
                    if palette.is_dark {
                        palette.background.weakest.color.scale_alpha(0.6)
                    } else {
                        palette.background.strong.color.scale_alpha(0.25)
                    }
                    .into(),
                ),
                ..Default::default()
            }
        })
        .into()
    }
}

fn format_window_label(window_secs: u64) -> String {
    if window_secs >= 3600 {
        let hours = window_secs / 3600;
        if hours >= 48 && hours.is_multiple_of(24) {
            format!("{}d", hours / 24)
        } else {
            format!("{hours}h")
        }
    } else if window_secs >= 60 {
        format!("{}m", window_secs / 60)
    } else {
        format!("{window_secs}s")
    }
}

fn format_range_pcts(slice: &SparklineSlice<'_>) -> Option<(String, String)> {
    let first = *slice.points.first()?;
    if !slice.min.is_finite() || !slice.max.is_finite() {
        return None;
    }
    let start = slice.min + (first as f32 / 255.0) * (slice.max - slice.min);
    if !start.is_finite() || start <= 0.0 {
        return None;
    }
    let to_pct = |val: f32| {
        let pct = (val - start) / start * 100.0;
        let pct = if pct.abs() < 0.005 { 0.0 } else { pct };
        data::util::pct_change(pct)
    };
    Some((to_pct(slice.max), to_pct(slice.min)))
}

enum SparklineMode {
    Background { y_scale: f32 },
    Expanded,
}

struct SparklineCanvas<'a> {
    slice: SparklineSlice<'a>,
    mode: SparklineMode,
    is_positive: bool,
    cache: Option<&'a canvas::Cache>,
}

impl SparklineCanvas<'_> {
    fn draw_geometry(
        &self,
        renderer: &Renderer,
        theme: &Theme,
        size: Size,
    ) -> Option<canvas::Geometry> {
        let points = self.slice.points;
        if points.len() < 2
            || self.slice.window_points < 2
            || size.width <= 0.0
            || size.height <= 0.0
        {
            return None;
        }

        let palette = theme.extended_palette();
        let (y_scale, pad_x, pad_y, line_width, area_alpha, line_alpha) = match self.mode {
            SparklineMode::Background { y_scale } => {
                let opacity = if palette.is_dark {
                    SPARKLINE_DARK_OPACITY_SCALE
                } else {
                    SPARKLINE_LIGHT_OPACITY_SCALE
                };
                (
                    y_scale,
                    0.0,
                    SPARKLINE_PADDING,
                    SPARKLINE_LINE_WIDTH,
                    SPARKLINE_AREA_ALPHA * opacity,
                    SPARKLINE_LINE_ALPHA * opacity,
                )
            }
            SparklineMode::Expanded => (
                1.0,
                0.0,
                EXPANDED_PADDING,
                EXPANDED_LINE_WIDTH,
                EXPANDED_AREA_ALPHA,
                EXPANDED_LINE_ALPHA,
            ),
        };

        let base_color = if self.is_positive {
            palette.success.weak.color
        } else {
            palette.danger.weak.color
        };

        let draw_into = |frame: &mut canvas::Frame| {
            let plot_w = (size.width - 2.0 * pad_x).max(1.0);
            let plot_h = (size.height - 2.0 * pad_y).max(1.0);
            let step_x = plot_w / (self.slice.window_points - 1) as f32;

            let to_point = |slot: usize, val: u8| -> Point {
                let x = pad_x + slot as f32 * step_x;
                let norm = 0.5 + ((val as f32 / 255.0) - 0.5) * y_scale;
                let y = pad_y + (1.0 - norm) * plot_h;
                Point::new(x, y)
            };

            let mut line_builder = canvas::path::Builder::new();
            let mut area_builder = canvas::path::Builder::new();

            let first = to_point(self.slice.start_slot, points[0]);
            line_builder.move_to(first);
            area_builder.move_to(Point::new(first.x, size.height));
            area_builder.line_to(first);

            for (i, &val) in points.iter().enumerate().skip(1) {
                let pt = to_point(self.slice.start_slot + i, val);
                line_builder.line_to(pt);
                area_builder.line_to(pt);
            }

            let last_slot = self.slice.start_slot + points.len() - 1;
            let last_x = pad_x + last_slot as f32 * step_x;
            area_builder.line_to(Point::new(last_x, size.height));
            area_builder.close();

            let gradient =
                canvas::gradient::Linear::new(Point::new(0.0, pad_y), Point::new(0.0, size.height))
                    .add_stop(0.0, base_color.scale_alpha(area_alpha))
                    .add_stop(1.0, base_color.scale_alpha(0.0));

            frame.fill(&area_builder.build(), gradient);
            frame.stroke(
                &line_builder.build(),
                canvas::Stroke::default()
                    .with_color(base_color.scale_alpha(line_alpha))
                    .with_width(line_width),
            );
        };

        let geometry = if let Some(cache) = self.cache {
            cache.draw(renderer, size, draw_into)
        } else {
            let mut frame = canvas::Frame::new(renderer, size);
            draw_into(&mut frame);
            frame.into_geometry()
        };

        Some(geometry)
    }
}

impl<M> canvas::Program<M> for SparklineCanvas<'_> {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        self.draw_geometry(renderer, theme, bounds.size())
            .into_iter()
            .collect()
    }
}
