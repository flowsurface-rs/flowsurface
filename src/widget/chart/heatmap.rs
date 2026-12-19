use super::{CrosshairLink, LinkedCrosshair};
mod instance;
mod layout;
pub mod scene;
pub mod ui;
pub mod view;

pub use instance::InstanceBuilder;

use crate::widget::chart::heatmap::scene::{InteractionKind, Scene};
use crate::widget::chart::heatmap::ui::AxisInteraction;
use crate::widget::chart::heatmap::ui::axisx::AxisXLabelCanvas;
use crate::widget::chart::heatmap::ui::axisy::AxisYLabelCanvas;
use crate::widget::chart::heatmap::ui::overlay::OverlayCanvas;

use self::layout::HeatmapLayout;
use crate::widget::chart::PANEL_SPLITTER_HEIGHT;
use crate::window::PixelRatio;
use data::chart::axis::PanelYValueRange;
use data::chart::heatmap::indicators::{HeatmapIndicators, HeatmapPanel};
use enum_map::EnumMap;
use exchange::TickerInfo;
use iced::advanced::widget::tree::{self, Tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout as iced_layout, renderer};
use iced::widget::shader::Program;
use iced::widget::{canvas, shader};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector, mouse};
use iced_core::mouse::{Click, click};
use iced_core::renderer::Quad;
use ui::indicator::IndicatorCanvas;

pub const DEFAULT_Y_AXIS_GUTTER: Length = Length::Fixed(66.0);
pub const DEFAULT_X_AXIS_HEIGHT: Length = Length::Fixed(24.0);

#[derive(Debug, Clone)]
pub enum Message {
    IndicatorYRangeChanged {
        kind: HeatmapPanel,
        range: Option<PanelYValueRange>,
    },
    PanelSplitChanged {
        index: usize,
        split: f32,
    },
    BoundsChanged(iced::Rectangle),
    PanDeltaPx(iced::Vector),
    ZoomAt {
        factor: f32,
        cursor: iced::Point,
    },
    ScrolledAxisY {
        factor: f32,
        cursor_y: f32,
        viewport_h: f32,
    },
    AxisYDoubleClicked,
    AxisXDoubleClicked,
    ScrolledAxisX {
        factor: f32,
        cursor_x: f32,
        viewport_w: f32,
    },
    DragZoomAxisXKeepAnchor {
        factor: f32,
        anchor_screen_x: f32,
        viewport_w: f32,
    },
    CursorMoved(CrosshairLink),
    PauseBtnClicked,
}

pub struct HeatmapShaderWidget<'a> {
    crosshair: CrosshairLink,
    scene: &'a Scene,
    x_axis: AxisXLabelCanvas<'a>,
    y_axis: AxisYLabelCanvas<'a>,
    overlay: OverlayCanvas<'a>,
    y_axis_gutter: Length,
    x_axis_height: Length,
    indicators: &'a HeatmapIndicators,
    ticker_info: TickerInfo,
    indicator_panels: &'a EnumMap<HeatmapPanel, scene::indicator::Panel>,
    pixel_ratio: PixelRatio,
}

impl<'a> HeatmapShaderWidget<'a> {
    pub fn new(
        scene: &'a Scene,
        x_axis: AxisXLabelCanvas<'a>,
        y_axis: AxisYLabelCanvas<'a>,
        overlay: OverlayCanvas<'a>,
        indicators: &'a HeatmapIndicators,
        ticker_info: TickerInfo,
        indicator_panels: &'a EnumMap<HeatmapPanel, scene::indicator::Panel>,
        pixel_ratio: PixelRatio,
    ) -> Self {
        Self {
            scene,
            indicators,
            ticker_info,
            indicator_panels,
            pixel_ratio,
            x_axis,
            y_axis,
            overlay,
            crosshair: CrosshairLink::Disabled,
            y_axis_gutter: DEFAULT_Y_AXIS_GUTTER,
            x_axis_height: DEFAULT_X_AXIS_HEIGHT,
        }
    }

    pub fn with_crosshair_link(mut self, link: CrosshairLink) -> Self {
        self.crosshair = link;
        self
    }

    pub fn with_y_axis_gutter(mut self, width: impl Into<Length>) -> Self {
        self.y_axis_gutter = width.into();
        self
    }

    pub fn with_x_axis_height(mut self, height: impl Into<Length>) -> Self {
        self.x_axis_height = height.into();
        self
    }
}

#[derive(Default)]
struct State {
    scene_state: <Scene as shader::Program<Message>>::State,

    x_axis_state: <AxisXLabelCanvas<'static> as canvas::Program<Message>>::State,
    pub y_axis_state: <AxisYLabelCanvas<'static> as canvas::Program<Message>>::State,
    overlay_state: <OverlayCanvas<'static> as canvas::Program<Message>>::State,

    // `Message::BoundsChanged` publishes when plot bounds change,
    // so `HeatmapShader` keeps working even if the current event is over an axis.
    last_plot_bounds: Option<Rectangle>,
    panel_drag: Option<PanelDrag>,
    indicator_axis_clicks: EnumMap<HeatmapPanel, Option<Click>>,
    // Used to publish one extra cursor event when exiting plot so cursor-dependent
    // labels/tooltips can be cleared without publishing every global mouse move.
    was_cursor_in_plot: bool,
    linked_time: std::cell::Cell<Option<exchange::UnixMs>>,
    linked_row: std::cell::Cell<Option<(i64, f32)>>,
}

enum PanelDrag {
    Splitter(usize),
    TimePan(iced::Point),
    IndicatorY {
        kind: HeatmapPanel,
        origin: iced::Point,
        initial_range: PanelYValueRange,
        bounds: Rectangle,
    },
}

impl State {
    fn apply_action(shell: &mut Shell<'_, Message>, action: iced::widget::canvas::Action<Message>) {
        let (message, redraw_request, event_status) = action.into_inner();

        shell.request_redraw_at(redraw_request);

        if let Some(message) = message {
            shell.publish(message);
        }

        if event_status == iced::event::Status::Captured {
            shell.capture_event();
        }
    }
}

impl<'a> Widget<Message, Theme, Renderer> for HeatmapShaderWidget<'a> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: Length::Fill,
            height: Length::Fill,
        }
    }

    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &iced_layout::Limits,
    ) -> iced_layout::Node {
        let size = limits.resolve(Length::Fill, Length::Fill, Size::ZERO);

        let gutter_w = iced_layout::Limits::new(Size::ZERO, size)
            .width(self.y_axis_gutter)
            .resolve(self.y_axis_gutter, Length::Shrink, Size::ZERO)
            .width
            .min(size.width)
            .max(0.0);
        let x_axis_h = iced_layout::Limits::new(Size::ZERO, size)
            .height(self.x_axis_height)
            .resolve(Length::Shrink, self.x_axis_height, Size::ZERO)
            .height
            .min(size.height)
            .max(0.0);

        layout::build_node(size, gutter_w, x_axis_h, self.indicators)
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        use iced::widget::canvas::Program as _;

        let geometry = HeatmapLayout::from_layout(layout, self.indicators);
        let plot_bounds = geometry.plot;
        let y_axis_bounds = geometry.y_axis;
        let x_axis_bounds = geometry.x_axis;

        let regions = &geometry.indicators;
        let stack_bounds = geometry.stack_bounds();
        self.x_axis.plot_bounds = Some(stack_bounds);
        let state = tree.state.downcast_mut::<State>();

        if Some(plot_bounds) != state.last_plot_bounds
            && plot_bounds.width > 0.0
            && plot_bounds.height > 0.0
        {
            state.last_plot_bounds = Some(plot_bounds);
            shell.publish(Message::BoundsChanged(plot_bounds));
        }

        let over_x = cursor.position_over(x_axis_bounds).is_some();
        let over_y = cursor.position_over(y_axis_bounds).is_some();
        let over_plot = cursor.position_over(plot_bounds).is_some();

        if matches!(
            event,
            Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft)
        ) {
            let position = cursor.position_in(stack_bounds);
            if position.is_some() || state.was_cursor_in_plot {
                let link = if self.crosshair.is_enabled() {
                    CrosshairLink::Enabled(position.map(|point| {
                        LinkedCrosshair {
                            time: self.x_axis.time.time_at_x(point.x, plot_bounds.width),
                            ticker: self.ticker_info.ticker,
                            price: cursor
                                .position_in(plot_bounds)
                                .and_then(|p| self.y_axis.price_at_y(p.y, plot_bounds)),
                        }
                    }))
                } else {
                    CrosshairLink::Disabled
                };
                shell.publish(Message::CursorMoved(link));
            }
            state.was_cursor_in_plot = position.is_some();
        }

        if matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
        ) {
            if state.panel_drag.take().is_some() {
                shell.capture_event();
            }
        } else {
            if let Event::Mouse(mouse::Event::CursorMoved { position }) = event {
                match &mut state.panel_drag {
                    Some(PanelDrag::TimePan(last)) => {
                        shell.publish(Message::PanDeltaPx(Vector::new(position.x - last.x, 0.0)));
                        *last = *position;
                        shell.capture_event();
                        return;
                    }

                    Some(PanelDrag::Splitter(index)) => {
                        let usable = plot_bounds.height
                            + regions
                                .iter()
                                .map(|region| region.bounds.height)
                                .sum::<f32>();

                        if let Some(split) = super::split_ratio_from_cursor(
                            position.y - stack_bounds.y,
                            *index,
                            regions.len() + 1,
                            usable,
                            PANEL_SPLITTER_HEIGHT,
                        ) {
                            shell.publish(Message::PanelSplitChanged {
                                index: *index,
                                split,
                            });
                        }

                        shell.capture_event();
                        return;
                    }

                    Some(PanelDrag::IndicatorY {
                        kind,
                        origin,
                        initial_range,
                        bounds,
                    }) => {
                        let delta = (origin.y - position.y).round() * 0.1;

                        if let Some(range) = self.indicator_panels[*kind].zoom_range(
                            *initial_range,
                            0.5,
                            delta,
                            bounds.height,
                            self.pixel_ratio,
                            kind.value_scale(self.indicators.config(), self.ticker_info),
                        ) {
                            shell.publish(Message::IndicatorYRangeChanged {
                                kind: *kind,
                                range: Some(range),
                            });
                        }

                        shell.capture_event();
                        return;
                    }
                    None => {}
                }
            }

            if matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
            ) {
                if let Some(region) = geometry.indicator_axis_at(cursor)
                    && let Some(position) = cursor.position()
                {
                    let kind = region.kind;
                    let bounds = region.bounds;
                    let click = Click::new(
                        position,
                        mouse::Button::Left,
                        state.indicator_axis_clicks[kind],
                    );
                    state.indicator_axis_clicks[kind] = Some(click);

                    if click.kind() == click::Kind::Double {
                        state.panel_drag = None;
                        shell.publish(Message::IndicatorYRangeChanged { kind, range: None });
                    } else if let Some(initial_range) = self.indicator_panels[kind].range(
                        kind.value_scale(self.indicators.config(), self.ticker_info),
                        bounds.height,
                        self.pixel_ratio,
                    ) {
                        state.panel_drag = Some(PanelDrag::IndicatorY {
                            kind,
                            origin: position,
                            initial_range,
                            bounds,
                        });
                    }

                    shell.capture_event();
                    return;
                }

                if let Some(index) = geometry.splitter_at(cursor) {
                    state.panel_drag = Some(PanelDrag::Splitter(index));
                    shell.capture_event();
                    return;
                }

                if geometry.indicator_plot_at(cursor).is_some() {
                    state.panel_drag = cursor.position().map(PanelDrag::TimePan);
                    shell.capture_event();
                    return;
                }
            }

            if let Event::Mouse(mouse::Event::WheelScrolled { delta }) = event
                && let Some(region) = geometry.indicator_axis_at(cursor)
                && let Some(position) = cursor.position()
            {
                let kind = region.kind;
                let bounds = region.bounds;
                let delta = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => *y,
                    mouse::ScrollDelta::Pixels { y, .. } => *y / 40.0,
                }
                .clamp(-6.0, 6.0);
                let panel = &self.indicator_panels[kind];

                if delta.abs() > f32::EPSILON
                    && let Some(initial) = panel.range(
                        kind.value_scale(self.indicators.config(), self.ticker_info),
                        bounds.height,
                        self.pixel_ratio,
                    )
                    && let Some(range) = panel.zoom_range(
                        initial,
                        f64::from(1.0 - (position.y - bounds.y) / bounds.height.max(1.0)),
                        delta,
                        bounds.height,
                        self.pixel_ratio,
                        kind.value_scale(self.indicators.config(), self.ticker_info),
                    )
                {
                    shell.publish(Message::IndicatorYRangeChanged {
                        kind,
                        range: Some(range),
                    });
                }

                shell.capture_event();
                return;
            }

            if let Event::Mouse(mouse::Event::WheelScrolled { delta }) = event
                && geometry.indicator_plot_at(cursor).is_some()
                && let Some(position) = cursor.position()
            {
                shell.publish(Message::ScrolledAxisX {
                    factor: ui::wheel_zoom_factor(*delta),
                    cursor_x: position.x - plot_bounds.x,
                    viewport_w: plot_bounds.width,
                });
                shell.capture_event();
                return;
            }
        }

        let x_dragging = matches!(
            state.x_axis_state.interaction,
            AxisInteraction::Panning { .. }
        );
        let y_dragging = matches!(
            state.y_axis_state.interaction,
            AxisInteraction::Panning { .. }
        );
        let plot_dragging = matches!(state.scene_state.kind, InteractionKind::Panning { .. });

        // If user releases outside the original bounds, we still want to reset panning state
        let is_release = matches!(
            event,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
        );

        if is_release {
            if let Some(a) =
                self.x_axis
                    .update(&mut state.x_axis_state, event, x_axis_bounds, cursor)
            {
                State::apply_action(shell, a);
            }

            if let Some(a) =
                self.y_axis
                    .update(&mut state.y_axis_state, event, y_axis_bounds, cursor)
            {
                State::apply_action(shell, a);
            }

            if let Some(a) = self
                .scene
                .update(&mut state.scene_state, event, plot_bounds, cursor)
            {
                State::apply_action(shell, a);
            }

            if let Some(a) =
                self.overlay
                    .update(&mut state.overlay_state, event, plot_bounds, cursor)
            {
                State::apply_action(shell, a);
            }

            return;
        }

        if (over_x || x_dragging)
            && let Some(a) =
                self.x_axis
                    .update(&mut state.x_axis_state, event, x_axis_bounds, cursor)
        {
            State::apply_action(shell, a);
        } else if (over_y || y_dragging)
            && let Some(a) =
                self.y_axis
                    .update(&mut state.y_axis_state, event, y_axis_bounds, cursor)
        {
            State::apply_action(shell, a);
        } else if over_plot || plot_dragging {
            if let Some(a) = self
                .scene
                .update(&mut state.scene_state, event, plot_bounds, cursor)
            {
                State::apply_action(shell, a);
            }

            if let Some(a) =
                self.overlay
                    .update(&mut state.overlay_state, event, plot_bounds, cursor)
            {
                State::apply_action(shell, a);
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let geometry = HeatmapLayout::from_layout(layout, self.indicators);
        let plot_bounds = geometry.plot;
        let y_axis_bounds = geometry.y_axis;
        let x_axis_bounds = geometry.x_axis;
        if plot_bounds.width < 1.0 || plot_bounds.height < 1.0 {
            return;
        }

        let stack_bounds = geometry.stack_bounds();
        let local = cursor.position_in(stack_bounds);
        let linked = self.crosshair.cursor().filter(|_| local.is_none());
        let linked_time = linked.map(|link| link.time).filter(|time| {
            (0.0..=plot_bounds.width).contains(&self.x_axis.time.screen_x(*time, plot_bounds.width))
        });
        let linked_row = linked
            .filter(|link| link.ticker == self.ticker_info.ticker)
            .and_then(|link| link.price)
            .and_then(|price| self.y_axis.linked_row(price, plot_bounds));
        let linked_overlay_cursor = linked_time.zip(linked_row).map(|(time, (_, y))| {
            iced::Point::new(self.x_axis.time.screen_x(time, plot_bounds.width), y)
        });
        let x_axis = AxisXLabelCanvas {
            plot_bounds: Some(stack_bounds),
            linked_time,
            ..self.x_axis
        };
        let y_axis = AxisYLabelCanvas {
            plot_bounds: Some(plot_bounds),
            linked_step: linked_row.map(|(step, _)| step),
            ..self.y_axis
        };
        let cursor_time = local
            .map(|position| x_axis.time.time_at_x(position.x, plot_bounds.width))
            .or(linked_time);
        let state = tree.state.downcast_ref::<State>();
        let linked_time_changed = state.linked_time.replace(linked_time) != linked_time;
        let linked_row_changed = state.linked_row.replace(linked_row) != linked_row;
        if linked_time_changed {
            x_axis.cache.clear();
        }
        if linked_row_changed {
            y_axis.cache.clear();
        }
        if linked_time_changed || linked_row_changed {
            self.overlay.tooltip_cache.clear();
        }

        {
            use iced_wgpu::primitive::Renderer;

            // 1) Shader
            renderer.draw_primitive(
                plot_bounds,
                self.scene.draw(&state.scene_state, cursor, plot_bounds),
            );
        }

        {
            use iced::widget::canvas::Program;
            use iced_core::Renderer;
            use iced_wgpu::graphics::geometry::Renderer as _;

            let overlay = OverlayCanvas {
                linked_cursor: linked_overlay_cursor,
                ..self.overlay
            };

            // 2) Overlay canvas on top of shader (same bounds)
            renderer.with_layer(plot_bounds, |renderer| {
                renderer.with_translation(Vector::new(plot_bounds.x, plot_bounds.y), |renderer| {
                    for layer in
                        overlay.draw(&state.overlay_state, renderer, theme, plot_bounds, cursor)
                    {
                        renderer.draw_geometry(layer);
                    }
                });
            });

            // 3) Axes canvases
            renderer.with_translation(Vector::new(x_axis_bounds.x, x_axis_bounds.y), |renderer| {
                for layer in
                    x_axis.draw(&state.x_axis_state, renderer, theme, x_axis_bounds, cursor)
                {
                    renderer.draw_geometry(layer);
                }
            });
            renderer.with_translation(Vector::new(y_axis_bounds.x, y_axis_bounds.y), |renderer| {
                for layer in
                    y_axis.draw(&state.y_axis_state, renderer, theme, y_axis_bounds, cursor)
                {
                    renderer.draw_geometry(layer);
                }
            });

            for region in &geometry.indicators {
                let kind = region.kind;
                let bounds = region.bounds;
                let panel = &self.indicator_panels[kind];
                let plot = region.plot_bounds(plot_bounds.width);

                let (primitive, range) = panel.prepare(
                    self.indicators,
                    kind,
                    x_axis.time,
                    plot,
                    self.ticker_info,
                    theme,
                    self.pixel_ratio,
                );

                {
                    use iced_wgpu::primitive::Renderer;
                    renderer.draw_primitive(plot, primitive);
                }

                let canvas = IndicatorCanvas {
                    indicators: self.indicators,
                    kind,
                    time: x_axis.time,
                    plot_width: plot_bounds.width,
                    cursor_time,
                    range,
                    ticker_info: self.ticker_info,
                };
                renderer.with_layer(bounds, |renderer| {
                    renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| {
                        for geometry in canvas.draw(&(), renderer, theme, bounds, cursor) {
                            renderer.draw_geometry(geometry);
                        }
                    });
                });
            }

            let x = cursor_time.map(|time| {
                (x_axis.time.screen_x(time, plot_bounds.width).round() + 0.5)
                    .clamp(0.0, plot_bounds.width)
            });
            let mut draw_crosshair = |bounds: Rectangle, y: Option<f32>| {
                let mut frame = canvas::Frame::new(renderer, bounds.size());
                let stroke = crate::style::chart_crosshair(theme);
                if let Some(x) = x {
                    frame.stroke(
                        &canvas::Path::line(
                            iced::Point::new(x, 0.0),
                            iced::Point::new(x, bounds.height),
                        ),
                        stroke,
                    );
                }
                if let Some(y) = y {
                    let y = (y.round() + 0.5).clamp(0.0, bounds.height);
                    frame.stroke(
                        &canvas::Path::line(
                            iced::Point::new(0.0, y),
                            iced::Point::new(plot_bounds.width, y),
                        ),
                        stroke,
                    );
                }
                renderer.with_layer(
                    Rectangle {
                        width: plot_bounds.width,
                        ..bounds
                    },
                    |renderer| {
                        renderer.with_translation(Vector::new(bounds.x, bounds.y), |renderer| {
                            renderer.draw_geometry(frame.into_geometry());
                        });
                    },
                );
            };
            if cursor.position_over(plot_bounds).is_none()
                && linked_overlay_cursor.is_none()
                && (x.is_some() || linked_row.is_some())
            {
                draw_crosshair(plot_bounds, linked_row.map(|(_, y)| y));
            }
            if x.is_some() {
                for region in &geometry.indicators {
                    draw_crosshair(region.bounds, None);
                }
            }

            let splitter_style = crate::style::split_ruler(theme);
            for region in &geometry.indicators {
                renderer.fill_quad(
                    Quad {
                        bounds: region.splitter,
                        snap: splitter_style.snap,
                        ..Default::default()
                    },
                    splitter_style.color,
                );
            }

            // 4) Splitters
            let splitter_color = splitter_style.color;

            // Divider above the shared time axis.
            let total_top_row_w = (plot_bounds.width + y_axis_bounds.width).max(0.0);
            if total_top_row_w >= 1.0 {
                renderer.fill_quad(
                    Quad {
                        bounds: Rectangle {
                            x: plot_bounds.x,
                            y: x_axis_bounds.y,
                            width: total_top_row_w,
                            height: 1.0,
                        },
                        snap: true,
                        ..Default::default()
                    },
                    splitter_color,
                );
            }

            if stack_bounds.height >= 1.0 {
                renderer.fill_quad(
                    Quad {
                        bounds: Rectangle {
                            x: plot_bounds.x + plot_bounds.width,
                            y: plot_bounds.y,
                            width: 1.0,
                            height: stack_bounds.height,
                        },
                        snap: true,
                        ..Default::default()
                    },
                    splitter_color,
                );
            }
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        use iced::widget::canvas::Program as _;

        let geometry = HeatmapLayout::from_layout(layout, self.indicators);
        let plot_bounds = geometry.plot;
        let y_axis_bounds = geometry.y_axis;
        let x_axis_bounds = geometry.x_axis;

        let state = tree.state.downcast_ref::<State>();

        if matches!(state.panel_drag, Some(PanelDrag::Splitter(_)))
            || geometry.splitter_at(cursor).is_some()
        {
            return mouse::Interaction::ResizingVertically;
        }
        if matches!(state.panel_drag, Some(PanelDrag::IndicatorY { .. }))
            || geometry.indicator_axis_at(cursor).is_some()
        {
            return mouse::Interaction::ResizingVertically;
        }
        if matches!(state.panel_drag, Some(PanelDrag::TimePan(_))) {
            return mouse::Interaction::Grabbing;
        }
        if geometry.indicator_plot_at(cursor).is_some() {
            return mouse::Interaction::Crosshair;
        }
        let over_x = cursor.position_over(x_axis_bounds).is_some();
        let over_y = cursor.position_over(y_axis_bounds).is_some();

        let x_dragging = matches!(
            state.x_axis_state.interaction,
            AxisInteraction::Panning { .. }
        );
        let y_dragging = matches!(
            state.y_axis_state.interaction,
            AxisInteraction::Panning { .. }
        );

        if over_x || x_dragging {
            self.x_axis
                .mouse_interaction(&state.x_axis_state, x_axis_bounds, cursor)
        } else if over_y || y_dragging {
            self.y_axis
                .mouse_interaction(&state.y_axis_state, y_axis_bounds, cursor)
        } else {
            self.overlay
                .mouse_interaction(&state.overlay_state, plot_bounds, cursor)
        }
    }
}

impl<'a> From<HeatmapShaderWidget<'a>> for Element<'a, Message, Theme, Renderer> {
    fn from(widget: HeatmapShaderWidget<'a>) -> Self {
        Element::new(widget)
    }
}

fn panel_colors(kind: HeatmapPanel, theme: &Theme) -> [iced::Color; 2] {
    let palette = theme.extended_palette();
    match kind {
        HeatmapPanel::Spread => [palette.primary.base.color; 2],
        HeatmapPanel::Depth => [palette.success.strong.color, palette.danger.strong.color],
    }
}
