use super::{CrosshairLink, navigation};
use iced::keyboard;
use scene::ZoomAxis::{self, Horizontal, Vertical};
mod instance;
mod layout;
pub mod scene;
pub mod ui;
pub mod view;

pub use instance::InstanceBuilder;

use crate::widget::chart::heatmap::scene::Scene;
use crate::widget::chart::heatmap::ui::axisx::AxisXLabelCanvas;
use crate::widget::chart::heatmap::ui::axisy::AxisYLabelCanvas;
use crate::widget::chart::heatmap::ui::overlay::OverlayCanvas;
use crate::widget::chart::heatmap::ui::{CanvasCaches, CanvasInvalidation};

use self::layout::HeatmapLayout;
use crate::widget::chart::PANEL_SPLITTER_HEIGHT;
use crate::window::PixelRatio;
use data::chart::axis::PanelYValueRange;
use data::chart::heatmap::indicators::{HeatmapIndicators, HeatmapPanel};
use enum_map::EnumMap;
use exchange::TickerInfo;
use iced::advanced::widget::tree::{self, Tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout as iced_layout, renderer};
use iced::widget::canvas;
use iced::widget::shader::Program;
use iced::{Element, Event, Length, Point, Rectangle, Renderer, Size, Theme, Vector, mouse};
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
    BoundsChanged {
        plot: Rectangle,
        cursor_pos: Option<iced::Point>,
    },
    PanDeltaPx(iced::Vector),
    Zoom {
        axis: ZoomAxis,
        target: f32,
        anchor: f32,
    },
    ResetAxis(ZoomAxis),
    CursorMoved(Option<iced::Point>),
    PauseBtnClicked,
}

pub struct HeatmapShaderWidget<'a> {
    crosshair: CrosshairLink,
    caches: &'a CanvasCaches,
    scene: &'a Scene,
    x_axis: AxisXLabelCanvas<'a>,
    y_axis: AxisYLabelCanvas<'a>,
    overlay: OverlayCanvas<'a>,
    y_axis_gutter: Length,
    indicators: &'a HeatmapIndicators,
    ticker_info: TickerInfo,
    indicator_panels: &'a EnumMap<HeatmapPanel, scene::indicator::Panel>,
    pixel_ratio: PixelRatio,
}

impl<'a> HeatmapShaderWidget<'a> {
    fn project_crosshair(
        &self,
        plot_bounds: Rectangle,
        local: Option<Point>,
        panning: bool,
    ) -> CrosshairGeometry {
        let linked = self.crosshair.cursor().filter(|_| local.is_none());
        let linked_time = linked.and_then(|link| {
            let x = self.x_axis.time.screen_x(link.time, plot_bounds.width);
            (0.0..=plot_bounds.width)
                .contains(&x)
                .then_some((link.time, x))
        });
        let linked_row = linked
            .filter(|link| link.ticker == self.ticker_info.ticker)
            .and_then(|link| link.price)
            .and_then(|price| self.y_axis.prices?.linked_row(price, plot_bounds.height));
        let linked_tooltip = linked_time
            .zip(linked_row)
            .map(|((_, x), (_, y))| Point::new(x, y));
        let time = self.overlay.time;
        let window = self.scene.params.depth_window(time.reference_bucket);
        CrosshairGeometry {
            scene_id: self.scene.id,
            time: linked_time,
            row: linked_row,
            tooltip: linked_tooltip,
            window: (*window.start(), *window.end(), time.origin),
            panning,
        }
    }

    pub fn new(
        scene: &'a Scene,
        x_axis: AxisXLabelCanvas<'a>,
        y_axis: AxisYLabelCanvas<'a>,
        overlay: OverlayCanvas<'a>,
        indicators: &'a HeatmapIndicators,
        ticker_info: TickerInfo,
        indicator_panels: &'a EnumMap<HeatmapPanel, scene::indicator::Panel>,
        pixel_ratio: PixelRatio,
        crosshair: CrosshairLink,
        caches: &'a CanvasCaches,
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
            crosshair,
            caches,
            y_axis_gutter: DEFAULT_Y_AXIS_GUTTER,
        }
    }

    pub fn with_y_axis_gutter(mut self, width: impl Into<Length>) -> Self {
        self.y_axis_gutter = width.into();
        self
    }
}

#[derive(Clone, Copy, Default)]
struct CrosshairGeometry {
    scene_id: u64,
    time: Option<(exchange::UnixMs, f32)>,
    row: Option<(i64, f32)>,
    tooltip: Option<iced::Point>,
    window: (i64, i64, f32),
    panning: bool,
}

#[derive(Default)]
struct State {
    modifiers: keyboard::Modifiers,
    last_crosshair: Option<CrosshairGeometry>,
    x_click: Option<Click>,
    y_click: Option<Click>,
    last_bounds: Option<(Rectangle, Rectangle)>,
    gesture: Option<Gesture>,
    indicator_axis_clicks: EnumMap<HeatmapPanel, Option<Click>>,
    was_cursor_in_stack: bool,
}

impl State {
    fn axis_pointer(&self, over_x: bool, over_y: bool) -> Option<mouse::Interaction> {
        use mouse::Interaction;
        let dragging = match self.gesture {
            Some(Gesture::Zoom { axis, .. }) => Some(axis),
            _ => None,
        };
        match dragging {
            Some(Horizontal) if over_x => Some(Interaction::Grabbing),
            _ if over_x => Some(Interaction::ResizingHorizontally),
            Some(Vertical) if over_y => Some(Interaction::Grabbing),
            Some(_) => Some(Interaction::default()),
            None if over_y => Some(Interaction::ResizingVertically),
            None => None,
        }
    }
}

enum Gesture {
    Pan(Point),
    Zoom {
        axis: ZoomAxis,
        origin: f32,
        anchor: f32,
        initial: f32,
    },
    Splitter(usize),
    TimePan(iced::Point),
    IndicatorY {
        kind: HeatmapPanel,
        origin: iced::Point,
        initial_range: PanelYValueRange,
        bounds: Rectangle,
    },
}

fn double_click(previous: &mut Option<Click>, position: Point) -> bool {
    let click = Click::new(position, mouse::Button::Left, *previous);
    *previous = Some(click);
    click.kind() == click::Kind::Double
}

fn zoom_target(initial: f32, delta: f32) -> f32 {
    initial * (delta / data::chart::axis::ZOOM_SENSITIVITY).exp()
}

impl HeatmapShaderWidget<'_> {
    fn drag(
        &self,
        gesture: &mut Gesture,
        position: Point,
        geometry: &HeatmapLayout,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    ) {
        let stack_bounds = geometry.stack_bounds();
        let regions = &geometry.indicators;
        match gesture {
            Gesture::Pan(last) => {
                if cursor.position_over(geometry.plot).is_some() {
                    let delta = position - *last;
                    *last = position;
                    shell.publish(Message::PanDeltaPx(delta));
                }
            }
            Gesture::Zoom {
                axis,
                origin,
                anchor,
                initial,
            } => {
                let delta = match axis {
                    Horizontal => navigation::drag_x(*origin - position.x),
                    Vertical => navigation::drag_y(*origin - position.y),
                };
                shell.publish(Message::Zoom {
                    axis: *axis,
                    anchor: *anchor,
                    target: zoom_target(*initial, delta),
                });
                shell.capture_event();
            }
            Gesture::TimePan(last) => {
                shell.publish(Message::PanDeltaPx(Vector::new(position.x - last.x, 0.0)));
                *last = position;
                shell.capture_event();
            }

            Gesture::Splitter(index) => {
                let usable = geometry.plot.height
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
            }

            Gesture::IndicatorY {
                kind,
                origin,
                initial_range,
                bounds,
            } => {
                let delta = navigation::drag_y(origin.y - position.y);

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
            }
        }
    }

    fn press(
        &self,
        state: &mut State,
        geometry: &HeatmapLayout,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    ) {
        state.gesture = None;
        if let Some(region) = geometry.indicator_axis_at(cursor)
            && let Some(position) = cursor.position()
        {
            let kind = region.kind;
            let bounds = region.bounds;
            if double_click(&mut state.indicator_axis_clicks[kind], position) {
                shell.publish(Message::IndicatorYRangeChanged { kind, range: None });
            } else if let Some(initial_range) = self.indicator_panels[kind].range(
                kind.value_scale(self.indicators.config(), self.ticker_info),
                bounds.height,
                self.pixel_ratio,
            ) {
                state.gesture = Some(Gesture::IndicatorY {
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
            state.gesture = Some(Gesture::Splitter(index));
            shell.capture_event();
            return;
        }

        if geometry.indicator_plot_at(cursor).is_some() {
            state.gesture = cursor.position().map(Gesture::TimePan);
            shell.capture_event();
            return;
        }
        if let Some(p) = cursor.position_over(geometry.x_axis) {
            shell.capture_event();
            if double_click(&mut state.x_click, p) {
                shell.publish(Message::ResetAxis(Horizontal));
            } else {
                state.gesture = Some(Gesture::Zoom {
                    axis: Horizontal,
                    origin: p.x,
                    anchor: self.horizontal_anchor(state, geometry, p),
                    initial: self.scene.cell.width_px(),
                });
            }
        } else if let Some(p) = cursor.position_over(geometry.y_axis) {
            shell.capture_event();
            if double_click(&mut state.y_click, p) {
                shell.publish(Message::ResetAxis(Vertical));
            } else {
                state.gesture = Some(Gesture::Zoom {
                    axis: Vertical,
                    origin: p.y,
                    anchor: geometry.y_axis.height * 0.5,
                    initial: self.scene.cell.height_px(),
                });
            }
        } else if let Some(p) = cursor.position_over(geometry.plot) {
            if ui::paused_control_hovered(self.overlay.is_paused, Some(geometry.plot), cursor) {
                shell.publish(Message::PauseBtnClicked);
            } else {
                state.gesture = Some(Gesture::Pan(p));
            }
        }
    }

    fn horizontal_anchor(&self, state: &State, geometry: &HeatmapLayout, position: Point) -> f32 {
        let width = geometry.plot.width;
        navigation::horizontal_anchor(
            state.modifiers,
            position.x - geometry.plot.x,
            self.scene.camera.chart_to_screen_x(0., width),
            width,
        )
    }

    fn wheel(
        &self,
        state: &State,
        delta: mouse::ScrollDelta,
        geometry: &HeatmapLayout,
        cursor: mouse::Cursor,
        shell: &mut Shell<'_, Message>,
    ) {
        if matches!(
            state.gesture,
            Some(Gesture::Zoom { .. } | Gesture::IndicatorY { .. })
        ) {
            shell.capture_event();
            return;
        }
        let Some(zoom) = navigation::wheel_deltas(delta) else {
            return;
        };
        let Some(position) = cursor.position() else {
            return;
        };
        if let Some(region) = geometry.indicator_axis_at(cursor) {
            let kind = region.kind;
            let bounds = region.bounds;
            let scale = kind.value_scale(self.indicators.config(), self.ticker_info);
            let panel = &self.indicator_panels[kind];

            if let Some(initial) = panel.range(scale, bounds.height, self.pixel_ratio)
                && let Some(range) = panel.zoom_range(
                    initial,
                    f64::from(1.0 - (position.y - bounds.y) / bounds.height.max(1.0)),
                    zoom.y,
                    bounds.height,
                    self.pixel_ratio,
                    scale,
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

        let cell = self.scene.cell;
        let (axis, anchor, target) = if let Some(p) = cursor.position_in(geometry.y_axis) {
            (Vertical, p.y, zoom_target(cell.height_px(), zoom.y))
        } else {
            if !cursor.is_over(geometry.x_axis)
                && geometry.indicator_plot_at(cursor).is_none()
                && !cursor.is_over(geometry.plot)
            {
                return;
            }
            let anchor = self.horizontal_anchor(state, geometry, position);
            (Horizontal, anchor, zoom_target(cell.width_px(), zoom.x))
        };
        shell.publish(Message::Zoom {
            axis,
            anchor,
            target,
        });
        shell.capture_event();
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
            .height(DEFAULT_X_AXIS_HEIGHT)
            .resolve(Length::Shrink, DEFAULT_X_AXIS_HEIGHT, Size::ZERO)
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
        let geometry = HeatmapLayout::from_layout(layout, self.indicators);
        let plot_bounds = geometry.plot;
        let stack_bounds = geometry.stack_bounds();
        let state = tree.state.downcast_mut::<State>();

        let cursor_pos = if matches!(event, Event::Mouse(mouse::Event::CursorLeft))
            || plot_bounds.width < 1.0
            || plot_bounds.height < 1.0
        {
            None
        } else {
            cursor.position_in(stack_bounds)
        };
        let bounds = Some((plot_bounds, stack_bounds));
        if bounds != state.last_bounds {
            state.last_bounds = bounds;
            shell.publish(Message::BoundsChanged {
                plot: plot_bounds,
                cursor_pos,
            });
            state.was_cursor_in_stack = cursor_pos.is_some();
        } else if matches!(
            event,
            Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft)
        ) {
            if cursor_pos.is_some() || state.was_cursor_in_stack {
                shell.publish(Message::CursorMoved(cursor_pos));
            }
            state.was_cursor_in_stack = cursor_pos.is_some();
        }

        if matches!(
            event,
            Event::Window(iced::window::Event::RedrawRequested(_))
        ) && plot_bounds.width >= 1.0
            && plot_bounds.height >= 1.0
        {
            let panning = matches!(state.gesture, Some(Gesture::Pan(_)));
            let current = self.project_crosshair(plot_bounds, cursor_pos, panning);
            let previous = state.last_crosshair.replace(current);
            CanvasInvalidation::crosshair(previous, current).apply(self.caches);
        }

        match event {
            Event::Keyboard(
                keyboard::Event::KeyPressed { modifiers, .. }
                | keyboard::Event::KeyReleased { modifiers, .. }
                | keyboard::Event::ModifiersChanged(modifiers),
            ) => state.modifiers = *modifiers,
            Event::Window(iced::window::Event::Unfocused) => {
                state.modifiers = keyboard::Modifiers::empty();
                state.gesture = None;
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
                if !matches!(state.gesture.take(), None | Some(Gesture::Pan(_))) =>
            {
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::CursorMoved { position }) => {
                if let Some(gesture) = &mut state.gesture {
                    self.drag(gesture, *position, &geometry, cursor, shell);
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                self.press(state, &geometry, cursor, shell);
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                self.wheel(state, *delta, &geometry, cursor, shell)
            }
            _ => {}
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
        let state = tree.state.downcast_ref::<State>();
        let panning = matches!(state.gesture, Some(Gesture::Pan(_)));
        let projected = self.project_crosshair(plot_bounds, local, panning);
        // A draw without a matching redraw update must leave the prepared caches intact.
        let stale = CanvasInvalidation::crosshair(state.last_crosshair, projected);
        let x_cache = stale.x_axis.then(canvas::Cache::default);
        let y_cache = stale.y_axis.then(canvas::Cache::default);
        let tooltip_cache = stale.overlay_tooltip.then(canvas::Cache::default);
        let CrosshairGeometry {
            time: linked_time,
            row: linked_row,
            tooltip: linked_tooltip,
            ..
        } = projected;
        let linked_time = linked_time.map(|(time, _)| time);
        let x_axis = AxisXLabelCanvas {
            cache: x_cache.as_ref().unwrap_or(self.x_axis.cache),
            plot_bounds: Some(stack_bounds),
            linked_time,
            ..self.x_axis
        };
        let y_axis = AxisYLabelCanvas {
            cache: y_cache.as_ref().unwrap_or(self.y_axis.cache),
            plot_bounds: Some(plot_bounds),
            linked_step: linked_row.map(|(step, _)| step),
            ..self.y_axis
        };
        let cursor_time = local
            .map(|position| x_axis.time.time_at_x(position.x, plot_bounds.width))
            .or(linked_time);
        {
            use iced_wgpu::primitive::Renderer;

            // 1) Shader
            renderer.draw_primitive(plot_bounds, self.scene.draw(&(), cursor, plot_bounds));
        }

        {
            use iced::widget::canvas::Program;
            use iced_core::Renderer;
            use iced_wgpu::graphics::geometry::Renderer as _;

            let overlay = OverlayCanvas {
                tooltip_cache: tooltip_cache.as_ref().unwrap_or(self.overlay.tooltip_cache),
                linked_cursor: linked_tooltip,
                ..self.overlay
            };

            // 2) Overlay canvas on top of shader (same bounds)
            renderer.with_layer(plot_bounds, |renderer| {
                renderer.with_translation(Vector::new(plot_bounds.x, plot_bounds.y), |renderer| {
                    for layer in overlay.draw(&panning, renderer, theme, plot_bounds, cursor) {
                        renderer.draw_geometry(layer);
                    }
                });
            });

            // 3) Axes canvases
            renderer.with_translation(Vector::new(x_axis_bounds.x, x_axis_bounds.y), |renderer| {
                for layer in x_axis.draw(&(), renderer, theme, x_axis_bounds, cursor) {
                    renderer.draw_geometry(layer);
                }
            });
            renderer.with_translation(Vector::new(y_axis_bounds.x, y_axis_bounds.y), |renderer| {
                for layer in y_axis.draw(&(), renderer, theme, y_axis_bounds, cursor) {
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
                && linked_tooltip.is_none()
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
        let geometry = HeatmapLayout::from_layout(layout, self.indicators);
        let plot_bounds = geometry.plot;
        let y_axis_bounds = geometry.y_axis;
        let x_axis_bounds = geometry.x_axis;

        let state = tree.state.downcast_ref::<State>();

        if matches!(state.gesture, Some(Gesture::Splitter(_)))
            || geometry.splitter_at(cursor).is_some()
        {
            return mouse::Interaction::ResizingVertically;
        }
        if matches!(state.gesture, Some(Gesture::IndicatorY { .. }))
            || geometry.indicator_axis_at(cursor).is_some()
        {
            return mouse::Interaction::ResizingVertically;
        }
        if matches!(state.gesture, Some(Gesture::TimePan(_))) {
            return mouse::Interaction::Grabbing;
        }
        if geometry.indicator_plot_at(cursor).is_some() {
            return mouse::Interaction::Crosshair;
        }
        if let Some(pointer) =
            state.axis_pointer(cursor.is_over(x_axis_bounds), cursor.is_over(y_axis_bounds))
        {
            pointer
        } else {
            canvas::Program::mouse_interaction(
                &self.overlay,
                &matches!(state.gesture, Some(Gesture::Pan(_))),
                plot_bounds,
                cursor,
            )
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
