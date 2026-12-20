use crate::widget::chart::Y_AXIS_LABEL_LEFT_INSET;
use crate::widget::chart::heatmap::{Message, ui::AXIS_TEXT_SIZE, view::PriceView};
use data::chart::ticks::y::{PriceAxis, TickValue};
use exchange::unit::{MinTicksize, Price, PriceStep};
use iced::{Rectangle, Renderer, Theme, widget::canvas};
use iced_core::mouse;

/// Rough vertical spacing (in screen pixels) between Y-axis labels.
const LABEL_TARGET_PX: f32 = 48.0;

pub struct AxisYLabelCanvas<'a> {
    pub linked_step: Option<i64>,
    pub cache: &'a iced::widget::canvas::Cache,
    pub plot_bounds: Option<Rectangle>,
    pub is_paused: bool,
    pub prices: Option<PriceView<'a>>,
    /// Rounds/formats labels to a decade step (e.g. power=-2 => 0.01).
    pub label_precision: MinTicksize,
}

impl AxisYLabelCanvas<'_> {
    pub fn width(base_price: Option<Price>, label_precision: MinTicksize) -> Option<iced::Length> {
        let value = base_price?.to_string(label_precision);
        let width = (value.len() as f32 * AXIS_TEXT_SIZE * 0.8).max(72.0);

        Some(iced::Length::Fixed(width.ceil()))
    }
}

impl canvas::Program<Message> for AxisYLabelCanvas<'_> {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let Some(prices) = self.prices else {
            return vec![];
        };
        let palette = theme.extended_palette();

        let tick_labels = self.cache.draw(renderer, bounds.size(), |frame| {
            let step = PriceStep {
                units: prices.step.units.max(1),
            };
            let (lowest_price, highest_price) = prices.label_bounds(bounds.height);
            let labels_can_fit = (bounds.height / LABEL_TARGET_PX).floor() as i32;

            // Universal row-aligned price grid (same machinery as the kline
            // chart); lives in `data::chart::ticks`. Fall back to a grid of
            // exactly the row step when no coarser "nice" grid fits.
            let axis = PriceAxis::new(step, Some(self.label_precision));
            let mut ticks = axis.ticks(
                lowest_price.to_f64(),
                highest_price.to_f64(),
                labels_can_fit,
            );
            if ticks.ticks.is_empty() {
                ticks = axis.ticks_from_row(lowest_price.to_f64(), highest_price.to_f64());
            }

            let height = bounds.height;
            let size = iced::Size::new(bounds.width, AXIS_TEXT_SIZE + 6.0);
            let half = size.height * 0.5;
            let cursor_step =
                if super::paused_control_hovered(self.is_paused, self.plot_bounds, cursor) {
                    None
                } else {
                    self.plot_bounds
                        .and_then(|plot| cursor.position_in(plot))
                        .map(|p| prices.cursor_step(p.y, height))
                        .or(self.linked_step)
                };
            let cursor_y = cursor_step.map(|step| prices.screen_y(step, height));
            let base_y = prices.screen_y(0, height);
            let clip = |y: f32| (y - half, y + half);
            let cursor_overlaps = |range| cursor_y.is_some_and(|y| ranges_overlap(range, clip(y)));
            let text = |y, content, color| canvas::Text {
                content,
                position: iced::Point::new(Y_AXIS_LABEL_LEFT_INSET, y),
                color,
                size: AXIS_TEXT_SIZE.into(),
                font: crate::style::AZERET_MONO,
                align_x: iced::Alignment::Start.into(),
                align_y: iced::Alignment::Center.into(),
                ..Default::default()
            };

            for tick in ticks.ticks {
                let TickValue::PriceUnits(units) = tick.value else {
                    continue;
                };
                let delta = units.saturating_sub(prices.base.units);
                if delta % step.units != 0 {
                    continue;
                }
                let y = prices.screen_y(delta / step.units, height);
                let tick_half = AXIS_TEXT_SIZE * 0.7;
                let range = (y - tick_half, y + tick_half);
                if (0.0..=height).contains(&y)
                    && !cursor_overlaps(range)
                    && !ranges_overlap(range, clip(base_y))
                {
                    frame.fill_text(text(
                        y,
                        axis.format_units(units),
                        palette.background.base.text,
                    ));
                }
            }

            if (0.0..=height).contains(&base_y) && !cursor_overlaps(clip(base_y)) {
                let bg = iced::Color {
                    a: 1.0,
                    ..palette.secondary.strong.color
                };
                frame.fill_rectangle(iced::Point::new(0.0, base_y - half), size, bg);
                frame.fill_text(text(
                    base_y,
                    axis.format(prices.base),
                    palette.primary.strong.text,
                ));
            }

            if let Some((step, y)) = cursor_step.zip(cursor_y) {
                let top = (y - half).clamp(0.0, (height - size.height).max(0.0));
                frame.fill_rectangle(
                    iced::Point::new(0.0, top),
                    size,
                    palette.background.strong.color,
                );
                frame.fill_text(text(
                    top + half,
                    axis.format(prices.label_price(step)),
                    palette.background.strong.text,
                ));
            }
        });

        vec![tick_labels]
    }
}

fn ranges_overlap(a: (f32, f32), b: (f32, f32)) -> bool {
    a.1 >= b.0 && a.0 <= b.1
}
