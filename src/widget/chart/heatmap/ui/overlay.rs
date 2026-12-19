use crate::style;
use crate::widget::chart::heatmap::Message;
use crate::widget::chart::heatmap::scene::Scene;
use crate::widget::chart::heatmap::scene::depth_grid::GridRing;
use crate::widget::chart::heatmap::ui;
use crate::widget::chart::heatmap::view;

use data::util::abbr_large_numbers;
use exchange::unit::Qty;

use iced::widget::canvas::Path;
use iced::{Alignment, Point, Rectangle, Renderer, Theme, mouse, widget::canvas};

const TOOLTIP_WIDTH: f32 = 204.0;
const TOOLTIP_HEIGHT: f32 = 66.0;
const TOOLTIP_PADDING: f32 = 12.0;
const TOOLTIP_COL_GAP_PX: f32 = 2.0;

const OVERLAY_LABEL_PAD_PX: f32 = 6.0;
const OVERLAY_SCALE_LABEL_TEXT_SIZE: f32 = style::text_size::TINY;

const TOOLTIP_ROW_OFFSETS: [i64; 3] = [1, 0, -1];
const TOOLTIP_COL_OFFSETS: [i64; 4] = [-2, -1, 0, 1];

const HIGHLIGHT_CROSSHAIR_GAP_PX: f32 = 1.0;
const HIGHLIGHT_BORDER_WIDTH_PX: f32 = 1.0;
const HIGHLIGHT_BORDER_ALPHA: f32 = 0.95;

#[derive(Debug, Clone, Copy)]
struct TooltipLayout {
    rect: Rectangle,
    cell_w: f32,
    cell_h: f32,
    col_gap: f32,
}

impl TooltipLayout {
    fn from_cursor(bounds: Rectangle, local_x: f32, local_y: f32) -> Self {
        let should_draw_below = local_y < TOOLTIP_HEIGHT + TOOLTIP_PADDING;
        let should_draw_left = local_x > bounds.width - (TOOLTIP_WIDTH + TOOLTIP_PADDING);

        let x = if should_draw_left {
            local_x - TOOLTIP_WIDTH - TOOLTIP_PADDING
        } else {
            local_x + TOOLTIP_PADDING
        };

        let y = if should_draw_below {
            local_y + TOOLTIP_PADDING
        } else {
            local_y - TOOLTIP_HEIGHT - TOOLTIP_PADDING
        };

        let rect = Rectangle {
            x: x.max(0.0),
            y: y.max(0.0),
            width: TOOLTIP_WIDTH,
            height: TOOLTIP_HEIGHT,
        };

        let col_count = TOOLTIP_COL_OFFSETS.len() as f32;
        let col_gap = TOOLTIP_COL_GAP_PX;
        let cell_w = (TOOLTIP_WIDTH - ((col_count - 1.0) * col_gap)) / col_count;
        let cell_h = TOOLTIP_HEIGHT / (TOOLTIP_ROW_OFFSETS.len() as f32);

        Self {
            rect,
            cell_w,
            cell_h,
            col_gap,
        }
    }

    fn cell_center(&self, row_idx: usize, col_idx: usize) -> Point {
        let x = self.rect.x + ((col_idx as f32) * (self.cell_w + self.col_gap)) + self.cell_w / 2.0;
        let y = self.rect.y + ((row_idx as f32) * self.cell_h) + self.cell_h / 2.0;
        Point::new(x, y)
    }

    fn avoid_overlap(mut self, bounds: Rectangle, blocked: Rectangle) -> Self {
        if !Self::rects_overlap(self.rect, blocked) {
            return self;
        }

        let max_x = (bounds.width - self.rect.width).max(0.0);
        let max_y = (bounds.height - self.rect.height).max(0.0);

        let move_left_x = (blocked.x - TOOLTIP_PADDING - self.rect.width).clamp(0.0, max_x);
        let left_rect = Rectangle {
            x: move_left_x,
            ..self.rect
        };
        if !Self::rects_overlap(left_rect, blocked) {
            self.rect = left_rect;
            return self;
        }

        let move_down_y = (blocked.y + blocked.height + TOOLTIP_PADDING).clamp(0.0, max_y);
        let down_rect = Rectangle {
            y: move_down_y,
            ..self.rect
        };
        if !Self::rects_overlap(down_rect, blocked) {
            self.rect = down_rect;
            return self;
        }

        let move_up_y = (blocked.y - TOOLTIP_PADDING - self.rect.height).clamp(0.0, max_y);
        self.rect.y = move_up_y;
        self
    }

    fn rects_overlap(a: Rectangle, b: Rectangle) -> bool {
        let a_right = a.x + a.width;
        let a_bottom = a.y + a.height;
        let b_right = b.x + b.width;
        let b_bottom = b.y + b.height;

        a.x < b_right && a_right > b.x && a.y < b_bottom && a_bottom > b.y
    }
}

#[derive(Clone, Copy)]
pub struct OverlayCanvas<'a> {
    pub tooltip_cache: &'a iced::widget::canvas::Cache,
    pub scale_labels_cache: &'a iced::widget::canvas::Cache,

    pub scene: &'a Scene,
    pub depth_grid: &'a GridRing,
    pub time: view::TimeView<'a>,
    pub qty_scale: f32,

    pub geometry: Option<view::OverlayGeometry>,

    /// Max qty used to scale the volume strip bars (display units).
    pub volume_strip_max_qty: Option<Qty>,
    /// Max qty used to scale the latest profile bars (display units).
    pub depth_profile_max_qty: Option<Qty>,
    /// Max qty used to scale the volume profile bars (display units, total=buy+sell).
    pub volume_profile_max_qty: Option<Qty>,

    pub is_paused: bool,
    pub linked_cursor: Option<iced::Point>,
}

impl<'a> canvas::Program<Message> for OverlayCanvas<'a> {
    type State = bool;
    fn draw(
        &self,
        panning: &bool,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        if bounds.width <= 1.0 || bounds.height <= 1.0 {
            return vec![];
        }

        let scale_labels = self
            .scale_labels_cache
            .draw(renderer, bounds.size(), |frame| {
                let palette = theme.extended_palette();

                if self.is_paused {
                    self.draw_paused_control(frame, theme, bounds, cursor);
                }

                let Some(geometry) = self.geometry else {
                    return;
                };
                let width = bounds.width;
                let pad = OVERLAY_LABEL_PAD_PX;
                let mut label =
                    |qty: Qty, position: Point, horizontal: Alignment, vertical: Alignment| {
                        frame.fill_text(canvas::Text {
                            content: abbr_large_numbers(f64::from(qty)),
                            position,
                            size: iced::Pixels(OVERLAY_SCALE_LABEL_TEXT_SIZE),
                            color: palette.background.base.text.scale_alpha(0.85),
                            font: style::AZERET_MONO,
                            align_x: horizontal.into(),
                            align_y: vertical.into(),
                            ..canvas::Text::default()
                        });
                    };
                let strip = geometry.volume_strip_height_px.clamp(0.0, bounds.height);
                if let Some(qty) = self.volume_strip_max_qty
                    && strip >= 16.0
                {
                    label(
                        qty,
                        Point::new(width - pad, bounds.height - strip),
                        Alignment::End,
                        Alignment::Center,
                    );
                }
                if let Some(qty) = self.depth_profile_max_qty
                    && geometry.depth_profile_max_width_px > 0.0
                {
                    let x = self
                        .scene
                        .camera
                        .chart_to_screen_x(geometry.depth_profile_max_width_px, width);
                    if (0.0..=width).contains(&x) {
                        label(qty, Point::new(x, pad), Alignment::End, Alignment::Start);
                    }
                }
                if let Some(qty) = self.volume_profile_max_qty
                    && geometry.volume_profile_max_width_px > 0.0
                {
                    let end = geometry.left_edge_px + geometry.volume_profile_max_width_px;
                    let x = self.scene.camera.chart_to_screen_x(end, width);
                    if (0.0..=width).contains(&x) {
                        label(
                            qty,
                            Point::new((x - pad).clamp(0.0, width), pad),
                            Alignment::Start,
                            Alignment::Start,
                        );
                    }
                }
            });

        let (local_x, local_y) = if let Some(pos) = cursor.position_over(bounds) {
            if self.is_paused && ui::paused_control_rect(bounds).contains(pos) {
                return vec![scale_labels];
            }
            (pos.x - bounds.x, pos.y - bounds.y)
        } else if let Some(pos) = self.linked_cursor {
            (pos.x, pos.y)
        } else {
            return vec![scale_labels];
        };

        let tooltip = self.tooltip_cache.draw(renderer, bounds.size(), |frame| {
            let cell_height = self.scene.cell.height_px();

            if self.depth_grid.tex_w() == 0
                || self.depth_grid.tex_h() == 0
                || !self.time.origin.is_finite()
            {
                return;
            }

            let [chart_x, chart_y] =
                self.scene
                    .camera
                    .screen_to_chart(local_x, local_y, bounds.size());

            if !chart_x.is_finite() {
                return;
            }
            let base_bucket_abs = self.time.bucket_at_chart_x(chart_x);
            let snapped_chart_x = self.time.chart_x(base_bucket_abs);

            let steps_per_y_bin = self.scene.params.steps_per_y_bin();
            let base_rel_y_bin = {
                let steps_at_y = super::step_floor_from_chart_y(chart_y, cell_height);
                steps_at_y / steps_per_y_bin.max(1)
            };

            let bin_height = cell_height * steps_per_y_bin as f32;
            let snapped_chart_y = view::bin_center(base_rel_y_bin, bin_height);

            let snap_px_x = self
                .scene
                .camera
                .chart_to_screen_x(snapped_chart_x, bounds.width);
            let snap_px_y = self
                .scene
                .camera
                .chart_to_screen_y(snapped_chart_y, bounds.height);

            let x = (snap_px_x.round() + 0.5).clamp(0.0, bounds.width);
            let y = (snap_px_y.round() + 0.5).clamp(0.0, bounds.height);

            if *panning {
                self.draw_crosshair(frame, theme, bounds, x, y, None);
                return;
            }

            let y_start_bin = self.scene.params.heatmap_start_bin();

            let window = self.scene.params.depth_window(self.time.reference_bucket);
            let cells = TOOLTIP_ROW_OFFSETS.map(|dy| {
                let row = base_rel_y_bin
                    .saturating_add(dy)
                    .saturating_sub(y_start_bin);
                TOOLTIP_COL_OFFSETS.map(|dx| {
                    let bucket = base_bucket_abs.saturating_add(dx);
                    if self.time.chart_x(bucket) > 0.0 {
                        return None;
                    }
                    self.depth_grid.quantities_at(bucket, row, &window)
                })
            });

            if cells.iter().flatten().all(Option::is_none) {
                self.draw_crosshair(frame, theme, bounds, x, y, None);
                return;
            }

            if let Some(neighborhood_rect) = self.tooltip_neighborhood_rect_px(
                bounds,
                bin_height,
                base_rel_y_bin,
                base_bucket_abs,
            ) {
                self.draw_crosshair(frame, theme, bounds, x, y, Some(neighborhood_rect));
                self.draw_neighborhood_outline(frame, theme, neighborhood_rect);
            } else {
                self.draw_crosshair(frame, theme, bounds, x, y, None);
            }

            let palette = theme.extended_palette();
            let bg = palette.background.weakest.color.scale_alpha(0.90);
            let mut layout = TooltipLayout::from_cursor(bounds, local_x, local_y);

            if self.is_paused {
                layout = layout.avoid_overlap(bounds, self.paused_control_local_rect(bounds));
            }

            frame.fill_rectangle(layout.rect.position(), layout.rect.size(), bg);

            for (row_idx, row) in cells.into_iter().enumerate() {
                for (col_idx, pair) in row.into_iter().enumerate() {
                    let Some((bid_u32, ask_u32)) = pair else {
                        continue;
                    };
                    let (is_bid, qty_u32) = if bid_u32 >= ask_u32 {
                        (true, bid_u32)
                    } else {
                        (false, ask_u32)
                    };

                    let qty: f32 = (qty_u32 as f32) / self.qty_scale;
                    let color = if is_bid {
                        palette.success.strong.color
                    } else {
                        palette.danger.strong.color
                    };

                    frame.fill_text(canvas::Text {
                        content: abbr_large_numbers(qty as f64),
                        position: layout.cell_center(row_idx, col_idx),
                        size: iced::Pixels(crate::style::text_size::TINY),
                        color: color.scale_alpha(0.95),
                        align_x: Alignment::Center.into(),
                        align_y: Alignment::Center.into(),
                        font: crate::style::AZERET_MONO,
                        ..canvas::Text::default()
                    });
                }
            }
        });

        vec![tooltip, scale_labels]
    }

    fn mouse_interaction(
        &self,
        panning: &bool,
        bounds: iced::Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if let Some(pos) = cursor.position_over(bounds) {
            if self.is_paused && ui::paused_control_rect(bounds).contains(pos) {
                return mouse::Interaction::Pointer;
            }

            if *panning {
                mouse::Interaction::Grabbing
            } else {
                mouse::Interaction::Crosshair
            }
        } else {
            mouse::Interaction::default()
        }
    }
}

impl<'a> OverlayCanvas<'a> {
    fn paused_control_local_rect(&self, bounds: Rectangle) -> Rectangle {
        ui::paused_control_rect(Rectangle {
            x: 0.0,
            y: 0.0,
            ..bounds
        })
    }

    fn draw_paused_control(
        &self,
        frame: &mut canvas::Frame,
        theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) {
        let palette = theme.extended_palette();
        let control_rect = self.paused_control_local_rect(bounds);

        let icon_size = ui::pause_icon_size(bounds);
        let icon_rect = Rectangle {
            x: control_rect.x + control_rect.width - ui::PAUSED_CTRL_BG_PAD_X - icon_size,
            y: control_rect.y + ((control_rect.height - icon_size) * 0.5),
            width: icon_size,
            height: icon_size,
        };

        let hovered = ui::paused_control_hovered(self.is_paused, Some(bounds), cursor);

        let alpha = if hovered { 0.72 } else { 0.50 };
        let bg_alpha = if hovered { 0.66 } else { 0.54 };

        frame.fill_rectangle(
            control_rect.position(),
            control_rect.size(),
            if palette.is_dark {
                palette.background.weak.color.scale_alpha(bg_alpha)
            } else {
                palette.background.strong.color.scale_alpha(bg_alpha)
            },
        );

        let inset = (icon_rect.width * 0.18).max(1.0);
        let left = icon_rect.x + inset;
        let right = icon_rect.x + icon_rect.width - inset;
        let top = icon_rect.y + inset;
        let bottom = icon_rect.y + icon_rect.height - inset;
        let mid_y = (top + bottom) * 0.5;

        let mut b = canvas::path::Builder::new();
        b.move_to(Point::new(left, top));
        b.line_to(Point::new(right, mid_y));
        b.line_to(Point::new(left, bottom));
        b.close();

        frame.fill(&b.build(), palette.primary.strong.color.scale_alpha(alpha));

        frame.fill_text(canvas::Text {
            content: ui::PAUSED_CTRL_TEXT.to_owned(),
            position: Point::new(
                icon_rect.x - ui::PAUSED_CTRL_ICON_GAP_PX,
                control_rect.y + (control_rect.height * 0.5),
            ),
            size: iced::Pixels(ui::PAUSED_CTRL_LABEL_TEXT_SIZE),
            color: palette.background.base.text.scale_alpha(0.82),
            font: style::AZERET_MONO,
            align_x: Alignment::End.into(),
            align_y: Alignment::Center.into(),
            ..canvas::Text::default()
        });
    }

    fn draw_crosshair(
        &self,
        frame: &mut canvas::Frame,
        theme: &Theme,
        bounds: Rectangle,
        x: f32,
        y: f32,
        exclude: Option<Rectangle>,
    ) {
        let stroke = style::chart_crosshair(theme);
        let mut line =
            |length: f32, point: fn(f32, f32) -> Point, fixed: f32, gap: Option<(f32, f32)>| {
                let mut segment = |start, end| {
                    if end > start {
                        frame.stroke(&Path::line(point(fixed, start), point(fixed, end)), stroke);
                    }
                };
                if let Some((start, end)) = gap {
                    segment(0.0, start);
                    segment(end, length);
                } else {
                    segment(0.0, length);
                }
            };
        let gap = HIGHLIGHT_CROSSHAIR_GAP_PX;
        let vertical = exclude
            .filter(|r| (r.x - gap..=r.x + r.width + gap).contains(&x))
            .map(|r| (r.y - gap, r.y + r.height + gap));
        let horizontal = exclude
            .filter(|r| (r.y - gap..=r.y + r.height + gap).contains(&y))
            .map(|r| (r.x - gap, r.x + r.width + gap));
        line(bounds.height, Point::new, x, vertical);
        line(bounds.width, |y, x| Point::new(x, y), y, horizontal);
    }

    fn draw_neighborhood_outline(&self, frame: &mut canvas::Frame, theme: &Theme, rect: Rectangle) {
        let mut rect_w = rect.width.max(0.0);
        let mut rect_h = rect.height.max(0.0);

        if rect_w < 1.0 || rect_h < 1.0 {
            return;
        }

        let palette = theme.extended_palette();

        let stroke = canvas::Stroke {
            style: canvas::Style::Solid(
                palette
                    .secondary
                    .strong
                    .color
                    .scale_alpha(HIGHLIGHT_BORDER_ALPHA),
            ),
            width: HIGHLIGHT_BORDER_WIDTH_PX,
            ..canvas::Stroke::default()
        };

        let x = rect.x.round() + 0.5;
        let y = rect.y.round() + 0.5;
        rect_w = (rect_w.round() - 1.0).max(0.0);
        rect_h = (rect_h.round() - 1.0).max(0.0);

        frame.stroke(
            &Path::rectangle(Point::new(x, y), iced::Size::new(rect_w, rect_h)),
            stroke,
        );
    }

    fn tooltip_neighborhood_rect_px(
        &self,
        bounds: Rectangle,
        y_bin_h_px: f32,
        base_rel_y_bin: i64,
        base_bucket_abs: i64,
    ) -> Option<Rectangle> {
        let min_col = TOOLTIP_COL_OFFSETS.iter().copied().min()?;
        let max_col = TOOLTIP_COL_OFFSETS.iter().copied().max()?;
        let min_row = TOOLTIP_ROW_OFFSETS.iter().copied().min()?;
        let max_row = TOOLTIP_ROW_OFFSETS.iter().copied().max()?;

        let left_bucket = base_bucket_abs.saturating_add(min_col);
        let right_bucket_excl = base_bucket_abs.saturating_add(max_col.saturating_add(1));

        let window = self.scene.params.depth_window(self.time.reference_bucket);
        let left_chart_x = self.time.chart_x(left_bucket.max(*window.start()));
        let right_chart_x = self.time.chart_x(right_bucket_excl).min(0.0);

        let min_rel_y_bin = base_rel_y_bin.saturating_add(min_row);
        let max_rel_y_bin = base_rel_y_bin.saturating_add(max_row);

        let top_chart_y = -((max_rel_y_bin as f32 + 1.0) * y_bin_h_px);
        let bottom_chart_y = -((min_rel_y_bin as f32) * y_bin_h_px);

        let [x0_px, y0_px] =
            self.scene
                .camera
                .chart_to_screen(left_chart_x, top_chart_y, bounds.size());
        let [x1_px, y1_px] =
            self.scene
                .camera
                .chart_to_screen(right_chart_x, bottom_chart_y, bounds.size());

        if !x0_px.is_finite() || !y0_px.is_finite() || !x1_px.is_finite() || !y1_px.is_finite() {
            return None;
        }

        let left_px = x0_px.min(x1_px).clamp(0.0, bounds.width);
        let right_px = x0_px.max(x1_px).clamp(0.0, bounds.width);
        let top_px = y0_px.min(y1_px).clamp(0.0, bounds.height);
        let bottom_px = y0_px.max(y1_px).clamp(0.0, bounds.height);

        let rect_w = (right_px - left_px).max(0.0);
        let rect_h = (bottom_px - top_px).max(0.0);

        if rect_w < 1.0 || rect_h < 1.0 {
            return None;
        }

        Some(Rectangle {
            x: left_px,
            y: top_px,
            width: rect_w,
            height: rect_h,
        })
    }
}
