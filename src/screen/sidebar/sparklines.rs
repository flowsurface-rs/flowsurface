use crate::connector::api::sparklines as api;
use crate::style::text_size;
use exchange::{
    Ticker,
    adapter::{MarketKind, Venue},
};
use iced::{
    Border, Element, Length, Point, Rectangle, Renderer, Subscription, Task, Theme, mouse, padding,
    widget::{Space, canvas, column, container, row, stack, text},
};
use rustc_hash::FxHashMap;
use std::time::Duration;

pub use crate::connector::api::sparklines::{MarketSparklines, SparklineSlice, unix_now_secs};

const SPARKLINES_CHECK_INTERVAL: u64 = 300;

const SPARKLINE_PADDING: f32 = 4.0;
const SPARKLINE_LINE_WIDTH: f32 = 1.25;
const SPARKLINE_AREA_ALPHA: f32 = 0.09;
const SPARKLINE_LINE_ALPHA: f32 = 0.21;
const SPARKLINE_DARK_OPACITY_SCALE: f32 = 1.0;
const SPARKLINE_LIGHT_OPACITY_SCALE: f32 = 2.0;

const EXPANDED_HEIGHT: f32 = 80.0;
const EXPANDED_PADDING: f32 = 6.0;
const EXPANDED_LINE_WIDTH: f32 = 1.5;
const EXPANDED_AREA_ALPHA: f32 = 0.22;
const EXPANDED_LINE_ALPHA: f32 = 0.85;

#[derive(Debug, Clone)]
pub enum Message {
    Refresh,
    MarketLoaded(Venue, MarketKind, MarketSparklines),
    MarketFailed(Venue, MarketKind, String),
}

pub struct SparklineStore {
    http: reqwest::Client,
    markets: FxHashMap<(Venue, MarketKind), MarketSparklines>,
}

impl SparklineStore {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            markets: FxHashMap::default(),
        }
    }

    pub fn init_task(
        &self,
        selected: impl IntoIterator<Item = (Venue, MarketKind)>,
    ) -> Task<Message> {
        Task::batch(
            selected
                .into_iter()
                .map(|(venue, market)| self.fetch_task(venue, market)),
        )
    }

    pub fn subscription() -> Subscription<Message> {
        iced::time::every(Duration::from_secs(SPARKLINES_CHECK_INTERVAL)).map(|_| Message::Refresh)
    }

    pub fn update(
        &mut self,
        message: Message,
        selected: impl IntoIterator<Item = (Venue, MarketKind)>,
    ) -> Option<Task<Message>> {
        match message {
            Message::Refresh => {
                let now_secs = unix_now_secs();
                let tasks: Vec<_> = selected
                    .into_iter()
                    .filter(|key| !self.markets.get(key).is_some_and(|s| s.is_fresh(now_secs)))
                    .map(|(venue, market)| self.fetch_task(venue, market))
                    .collect();
                (!tasks.is_empty()).then(|| Task::batch(tasks))
            }
            Message::MarketLoaded(venue, market, data) => {
                self.markets.insert((venue, market), data);
                None
            }
            Message::MarketFailed(venue, market, err) => {
                log::warn!("Sparklines fetch failed for {venue:?} {market:?}: {err}");
                None
            }
        }
    }

    pub fn fetch_missing(
        &self,
        markets: impl IntoIterator<Item = (Venue, MarketKind)>,
    ) -> Vec<Task<Message>> {
        markets
            .into_iter()
            .filter(|key| !self.markets.contains_key(key))
            .map(|(venue, market)| self.fetch_task(venue, market))
            .collect()
    }

    pub fn visible_slice(&self, ticker: &Ticker, now_secs: u64) -> Option<SparklineSlice<'_>> {
        let (symbol, market) = ticker.to_full_symbol_and_type();
        self.markets
            .get(&(ticker.exchange.venue(), market))
            .and_then(|market_data| market_data.visible_slice(&symbol, now_secs))
    }
    fn fetch_task(&self, venue: Venue, market: MarketKind) -> Task<Message> {
        Task::perform(
            api::fetch_market(self.http.clone(), venue, market),
            move |result| match result {
                Ok((data, _)) => Message::MarketLoaded(venue, market, data),
                Err(err) => Message::MarketFailed(venue, market, err),
            },
        )
    }
}

pub fn canvas_bg<'a, M: 'a>(
    slice: SparklineSlice<'a>,
    max_rel_range: f32,
    is_positive: bool,
) -> Element<'a, M> {
    let y_scale = if max_rel_range > 0.0 {
        (slice.rel_range / max_rel_range).clamp(0.0, 1.0).sqrt()
    } else {
        0.0
    };
    canvas(SparklineCanvas {
        slice,
        mode: SparklineMode::Background { y_scale },
        is_positive,
    })
    .width(Length::Fill)
    .height(Length::Fill)
    .into()
}

pub fn canvas_expanded<'a, M: 'a>(slice: SparklineSlice<'a>, is_positive: bool) -> Element<'a, M> {
    let window_label = format_window_label(slice.window_secs);
    let range_pcts = format_range_pcts(&slice);

    let chart_canvas = canvas(SparklineCanvas {
        slice,
        mode: SparklineMode::Expanded,
        is_positive,
    })
    .width(Length::Fill)
    .height(Length::Fill);

    let muted_label = |label: String, alpha: f32| {
        text(label)
            .size(text_size::TINY)
            .style(move |theme: &Theme| iced::widget::text::Style {
                color: Some(
                    theme
                        .extended_palette()
                        .background
                        .base
                        .text
                        .scale_alpha(alpha),
                ),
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
    .padding(padding::top(4).bottom(4).left(6).right(6))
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
            border: Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            ..Default::default()
        }
    })
    .into()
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
        let mut frame = canvas::Frame::new(renderer, bounds.size());

        let points = self.slice.points;
        if points.len() < 2
            || self.slice.window_points < 2
            || bounds.width <= 0.0
            || bounds.height <= 0.0
        {
            return vec![frame.into_geometry()];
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
            palette.success.base.color
        } else {
            palette.danger.base.color
        };

        let plot_w = (bounds.width - 2.0 * pad_x).max(1.0);
        let plot_h = (bounds.height - 2.0 * pad_y).max(1.0);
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
        area_builder.move_to(Point::new(first.x, bounds.height));
        area_builder.line_to(first);

        for (i, &val) in points.iter().enumerate().skip(1) {
            let pt = to_point(self.slice.start_slot + i, val);
            line_builder.line_to(pt);
            area_builder.line_to(pt);
        }

        let last_slot = self.slice.start_slot + points.len() - 1;
        let last_x = pad_x + last_slot as f32 * step_x;
        area_builder.line_to(Point::new(last_x, bounds.height));
        area_builder.close();

        let gradient =
            canvas::gradient::Linear::new(Point::new(0.0, pad_y), Point::new(0.0, bounds.height))
                .add_stop(0.0, base_color.scale_alpha(area_alpha))
                .add_stop(1.0, base_color.scale_alpha(0.0));

        frame.fill(&area_builder.build(), gradient);
        frame.stroke(
            &line_builder.build(),
            canvas::Stroke::default()
                .with_color(base_color.scale_alpha(line_alpha))
                .with_width(line_width),
        );

        vec![frame.into_geometry()]
    }
}
