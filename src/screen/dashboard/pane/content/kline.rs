mod drawing;
pub use drawing::DrawingToolState;
mod library;
pub use library::DrawingLibrary;
mod history;
mod indicator_browser;
mod layout;
mod presentation;
mod profile;
mod rebuild;
mod settings;
mod studies;
mod toolbar;
mod viewport;

use crate::connector::fetcher::{FetchCoordinator, FetchDemand, FetchKey, FetchRange};
use crate::layout::ChartResourcesMessage;
use crate::screen::dashboard::pane::ChartAction;
use crate::style;
use crate::theme::{ThemeAccents, ThemeState};
use crate::widget::chart::kline::studies::StudyObjectEvent;
use crate::widget::chart::kline::{
    IndicatorPresentationContext, KlineWidget, KlineWidgetEvent, MIN_FULL_CACHE_REFRESH_INTERVAL,
    PanelInteraction,
};
use crate::widget::inspector::{InspectorBody, InspectorContent, InspectorFooter};
use crate::widget::series_editor;
use crate::window::PixelRatio;

use data::chart::kline::{DataRequirements, TradeHistoryMode};
use drawing::{DrawingMessage, DrawingState, DrawingTools, DrawingUpdate};
use layout::{IndicatorRebuildReason, IndicatorState};
use settings::{InspectorEffect, InspectorState, SettingsContext};
use studies::{StudyChange, StudyCommand, StudySnapshot, StudyState};
use viewport::ViewportState;

pub use layout::{IndicatorCommand, IndicatorInputCommand, IndicatorStyleCommand};
pub use settings::Message as SettingsMessage;

use data::chart::Basis;
use data::chart::kline::composition::{
    ChartComposition, DEFAULT_MIN_PANEL_RATIO, MarkKind, PanelId, PanelScaleMode,
};
use data::chart::kline::footprint::{ClusterKind, ClusterScaling};
use data::chart::kline::indicators::manifest;
use data::chart::kline::series::KlineSeries;
use data::chart::kline::viewport::XAxis;
use data::chart::kline::{
    self as persisted, CandlestickConfig, ChartOptions, ChartSettings,
    DEFAULT_HORIZONTAL_SPACING_PX, FetchPlanInput, FootprintImbalanceConfig, FootprintPocConfig,
    HorizontalWorld, IndicatorId, IndicatorInputSource, IndicatorInstanceId,
    IndicatorInstanceStore, IndicatorOutputRef, KlineData, KlineStudy, LegendVisibility,
    LineStrokeStyle, SeriesColor, SettingsSnapshot, visible_window,
};

use exchange::adapter::StreamKind;
use exchange::{TickMultiplier, TickerInfo, Timeframe, UnixMs};

use std::time::Instant;

const DEFAULT_HORIZONTAL_OFFSET_UNITS: f32 = 8.0;
const DEFAULT_TICK_MULTIPLIER: TickMultiplier = TickMultiplier(25);
const FLOATING_TOOLBAR_MARGIN: f32 = 8.0;
const FLOATING_TOOLBAR_HANDLE_WIDTH: f32 = 28.0;
const FLOATING_TOOLBAR_HEIGHT: f32 = 36.0;
const SETTINGS_SIDEBAR_WIDTH: f32 = 240.0;

pub enum Action {
    OpenUrl(String),
    OpenNetworkSettings,
    FocusWidget(iced::widget::Id),
    ScrollWidgets(Vec<(iced::widget::Id, f32)>),
    SharedChartResources(Box<ChartResourcesMessage>),
}

#[derive(Default)]
pub struct ChartUpdate {
    pub demands: Vec<FetchDemand>,
    pub action: Option<Action>,
    pub settings_changed: bool,
}

impl ChartUpdate {
    fn action(action: Action) -> Self {
        Self {
            action: Some(action),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    Chart(KlineWidgetEvent),
    Drawing(drawing::Event),
    ToggleDrawingSidebar,
    CloseContextualSettings,
    SeriesEditor(series_editor::Message),
    IndicatorBrowser(indicator_browser::Message),
    IndicatorRebuildCompleted { job_id: u64 },
    Settings(SettingsMessage),
    SetTradeHistory(TradeHistoryMode),
    LoadTradeDates(UnixMs, UnixMs),
    JumpToDate(UnixMs),
    OpenNetworkSettings,
}

#[derive(Default, Clone, Copy)]
pub(super) enum JumpState {
    #[default]
    Idle,
    Queued(FetchDemand),
    Pending(FetchDemand),
    Failed(&'static str),
}

type TradeWindow = (UnixMs, UnixMs);

#[derive(Default)]
enum ManualHistory {
    #[default]
    Idle,
    Loading {
        windows: Vec<TradeWindow>,
        requested_at: UnixMs,
    },
    Failed(&'static str),
}

impl ManualHistory {
    fn load(range: TradeWindow, studies: Vec<TradeWindow>) -> Self {
        let requested_at = UnixMs::now();
        let mut windows = vec![range];
        windows.extend(studies.into_iter().filter_map(|(from, to)| {
            let to = to.min(requested_at);
            (from < to).then_some((from, to))
        }));
        Self::Loading {
            windows,
            requested_at,
        }
    }
}

pub struct KlineChart {
    pub selected_preset: Option<uuid::Uuid>,
    basis: Basis,
    viewport: ViewportState,
    options: ChartOptions,
    manual_history: ManualHistory,
    trade_request: uuid::Uuid,
    jump_state: JumpState,
    viewport_demands: Vec<FetchDemand>,
    data: KlineData,
    indicators: IndicatorState,
    drawings: DrawingState,
    panel_drawings: std::collections::BTreeMap<exchange::Ticker, Vec<persisted::DrawingConfig>>,
    studies: StudyState,
    inspector: InspectorState,
    indicator_browser: indicator_browser::State,
    drawing_sidebar_visible: bool,
    settings_reconfigure_pending: bool,
    render_invalidation: RenderInvalidation,
    last_maintenance_at: Instant,
}

struct PreparedSettings {
    primary_scale_inverted: bool,
    primary_series_style: Option<persisted::PrimarySeriesStyle>,
    options: ChartOptions,
    studies: StudySnapshot,
    composition: ChartComposition,
    instances: IndicatorInstanceStore,
}

impl PreparedSettings {
    fn from_snapshot(snapshot: &SettingsSnapshot) -> Result<Self, String> {
        let instances = snapshot.indicator_instance_store();
        let composition = if snapshot.panels.is_empty() {
            let mut composition = ChartComposition::prototype_kline();
            let volume = IndicatorId::parse("core.volume").expect("static ID is valid");
            if let Some(instance) = instances
                .instances()
                .iter()
                .find(|instance| instance.kind == volume)
            {
                let _ = composition.add_indicator(instance.id, volume);
            }
            composition
        } else {
            ChartComposition::from_parts(
                snapshot
                    .panels
                    .iter()
                    .map(persisted::panel_spec_from_config)
                    .collect(),
                snapshot.splits.clone(),
            )
            .ok_or("A chart must have exactly one price panel.")?
        };

        Ok(Self {
            primary_scale_inverted: snapshot.primary_scale_inverted,
            primary_series_style: snapshot.primary_series_style,
            options: snapshot.options,
            studies: StudySnapshot::from_settings(snapshot),
            composition,
            instances,
        })
    }

    fn into_snapshot(self) -> SettingsSnapshot {
        SettingsSnapshot {
            primary_scale_inverted: self.primary_scale_inverted,
            primary_series_style: self.primary_series_style,
            options: self.options,
            panels: self
                .composition
                .panels
                .into_iter()
                .map(|panel| persisted::panel_config_from_spec(&panel))
                .collect(),
            splits: self.composition.splits,
            active_studies: self.studies.settings.active,
            study_configs: self.studies.settings.configs,
            tpo_profile_edits: self.studies.edits,
            indicator_instances: self.instances.instances().to_vec(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Market,
    Configure,
    Restore,
}

impl KlineChart {
    pub fn new(basis: Basis, tickers: &[TickerInfo], ticker_store: &data::TickerStore) -> Self {
        let mut chart = Self::from_tickers(basis, tickers);
        chart.refresh(ticker_store, Refresh::Configure);
        chart
    }
    fn from_tickers(basis: Basis, tickers: &[TickerInfo]) -> Self {
        let base_ticker = tickers
            .first()
            .copied()
            .expect("Kline chart requires a base ticker");
        let tick_multiplier = DEFAULT_TICK_MULTIPLIER;
        let indicators = IndicatorState::new();

        let mut chart = Self {
            selected_preset: None,
            basis,
            viewport: ViewportState::default(),
            options: ChartOptions::default(),
            manual_history: ManualHistory::Idle,
            trade_request: uuid::Uuid::new_v4(),
            jump_state: JumpState::Idle,
            viewport_demands: Vec::new(),
            data: KlineData::new(base_ticker, tick_multiplier),
            indicators,
            drawings: DrawingState::default(),
            panel_drawings: Default::default(),
            studies: StudyState::default(),
            inspector: InspectorState::default(),
            indicator_browser: indicator_browser::State::default(),
            drawing_sidebar_visible: true,
            last_maintenance_at: Instant::now(),
            render_invalidation: RenderInvalidation::new(),
            settings_reconfigure_pending: false,
        };

        for &ticker in tickers {
            chart.data.add_ticker(ticker, basis);
        }
        chart.drawings.tools.set_basis(basis);
        chart
    }

    pub fn new_with_config(
        basis: Basis,
        tickers: &[TickerInfo],
        config: &persisted::Config,
        ticker_store: &data::TickerStore,
    ) -> Self {
        let mut chart = Self::from_tickers(basis, tickers);
        chart.apply_persisted_config(config);
        chart.viewport.reset_autoscale();
        chart.refresh(ticker_store, Refresh::Restore);
        chart.indicators.allow_partial_rebuilds();
        chart
    }

    pub fn update(
        &mut self,
        message: Message,
        chart_settings: &mut ChartSettings,
        library: &mut DrawingLibrary,
        ticker_store: &data::TickerStore,
    ) -> ChartUpdate {
        let mut result = ChartUpdate::default();
        match message {
            Message::IndicatorRebuildCompleted { job_id } => {
                self.complete_indicator_rebuild(job_id);
            }
            Message::ToggleDrawingSidebar => {
                if !self.close_contextual_settings() {
                    self.drawing_sidebar_visible = !self.drawing_sidebar_visible;
                    self.render_invalidation.invalidate();
                }
            }
            Message::CloseContextualSettings => {
                self.close_contextual_settings();
            }
            Message::IndicatorBrowser(message) => match message {
                indicator_browser::Message::OpenCatalog => {
                    self.indicator_browser.open_catalog();
                    return ChartUpdate::action(Action::SharedChartResources(Box::new(
                        ChartResourcesMessage::IndicatorCatalog(manifest::Message::Open),
                    )));
                }
                indicator_browser::Message::Back => {
                    self.indicator_browser.go_back();
                    return ChartUpdate::action(Action::FocusWidget(
                        self.indicator_browser.search_box_id(),
                    ));
                }
                indicator_browser::Message::CatalogSearchChanged(query) => {
                    self.indicator_browser.set_catalog_query(query);
                }
                indicator_browser::Message::ToggleCatalogEntry(id) => {
                    self.indicator_browser.toggle_catalog_entry(id);
                }
                indicator_browser::Message::Catalog(message) => {
                    return ChartUpdate::action(Action::SharedChartResources(Box::new(
                        ChartResourcesMessage::IndicatorCatalog(message),
                    )));
                }
                indicator_browser::Message::SearchChanged(query) => {
                    self.indicator_browser.set_search_query(query);
                }
                indicator_browser::Message::ToggleIndicator(indicator) => {
                    return self
                        .apply_browser_action(ChartCommand::AddIndicator(indicator), ticker_store);
                }
                indicator_browser::Message::ToggleStudy(study) => {
                    return self.apply_browser_action(
                        ChartCommand::Study(StudyCommand::Toggle(study)),
                        ticker_store,
                    );
                }
            },
            Message::OpenNetworkSettings => {
                return ChartUpdate::action(Action::OpenNetworkSettings);
            }
            Message::SetTradeHistory(mode) => {
                self.trade_request = uuid::Uuid::new_v4();
                self.options.trade_history = mode;
                self.manual_history = ManualHistory::Idle;
            }
            Message::LoadTradeDates(from, to) => {
                self.trade_request = uuid::Uuid::new_v4();
                self.manual_history = ManualHistory::load((from, to), Vec::new());
            }
            Message::JumpToDate(target) => {
                self.inspector.data.collapse_jump();
                return self.apply_command(ChartCommand::JumpToDate(target), ticker_store);
            }
            Message::Settings(message) => {
                if matches!(message, SettingsMessage::ToggleJumpToDate)
                    && !self.inspector.data.jump_expanded()
                {
                    self.inspector.data.open_jump(self.visible_center_time());
                    if matches!(self.jump_state, JumpState::Failed(_)) {
                        self.jump_state = JumpState::Idle;
                    }
                    self.reconcile_settings_target(ticker_store);
                    return ChartUpdate::default();
                }
                let effect = self
                    .with_settings_context(|inspector, context| inspector.update(message, context));
                let update = self.apply_inspector_effect(effect, ticker_store);
                self.reconcile_settings_target(ticker_store);
                return update;
            }
            Message::SeriesEditor(message) => {
                let effect = self.with_settings_context(|inspector, context| {
                    inspector.update(SettingsMessage::SeriesEditor(message), context)
                });
                let update = self.apply_inspector_effect(effect, ticker_store);
                self.reconcile_settings_target(ticker_store);
                return update;
            }
            Message::Drawing(message) => {
                let update = self.drawings.update(message, &mut chart_settings.drawing);
                self.apply_drawing_update(update);
            }
            Message::Chart(event) => {
                match event {
                    KlineWidgetEvent::CrosshairMoved(_) => {}
                    KlineWidgetEvent::Drawing(event) => {
                        let ticker = self.base_ticker_info().ticker;
                        let update = self.drawings.handle_widget_drawing_event(
                            event,
                            &chart_settings.drawing,
                            &mut || library.reserve_id(ticker),
                        );
                        self.apply_drawing_update(update);
                    }
                    KlineWidgetEvent::Study(event) => {
                        result =
                            self.apply_command(ChartCommand::StudyInteraction(event), ticker_store);
                    }
                    KlineWidgetEvent::StudySettings(id) => {
                        if self.studies.study(id).is_some() {
                            self.change_settings_target(ticker_store, |inspector| {
                                inspector.open_study(id)
                            });
                        }
                    }
                    KlineWidgetEvent::StudyVisibilityToggled(id) => {
                        result = self.apply_command(
                            ChartCommand::Study(StudyCommand::ToggleVisibility(id)),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::StudyRemove(id) => {
                        result = self.apply_command(
                            ChartCommand::Study(StudyCommand::Remove(id)),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::StudiesVisibilityToggled => {
                        result = self.apply_command(
                            ChartCommand::Study(StudyCommand::ToggleAllVisibility),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::StudiesExpansionToggled => {
                        result = self.apply_command(
                            ChartCommand::Study(StudyCommand::ToggleExpansion),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::StudiesRemove => {
                        result = self.apply_command(
                            ChartCommand::Study(StudyCommand::RemoveAll),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::UndoRequested => {
                        self.drawings.request_step(history::Direction::Undo);
                    }
                    KlineWidgetEvent::RedoRequested => {
                        self.drawings.request_step(history::Direction::Redo);
                    }
                    KlineWidgetEvent::EscapePressed => {
                        let _ = self.handle_escape();
                    }
                    KlineWidgetEvent::PrimaryScaleInversionRequested => {
                        self.drawings.finish_edit();
                        self.viewport.primary_scale_inverted =
                            !self.viewport.primary_scale_inverted;
                        result.settings_changed = true;
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::PanelInteraction(interaction) => match interaction {
                        PanelInteraction::YViewportChanged { panel_id, range } => {
                            let composition = &self.indicators.composition;
                            if self.viewport.set_panel_range(composition, panel_id, range) {
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::YViewportReset { panel_id } => {
                            let composition = &self.indicators.composition;
                            if self.viewport.reset_panel_range(composition, panel_id) {
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::SplitChanged { index, split } => {
                            self.drawings.finish_edit();
                            if self.indicators.composition.set_split(
                                index,
                                split,
                                DEFAULT_MIN_PANEL_RATIO,
                            ) {
                                self.drawings.clear_history();
                                result.settings_changed = true;
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::MoveUp { index } => {
                            self.drawings.finish_edit();
                            if index > 0 && self.indicators.composition.move_panel(index, index - 1)
                            {
                                result.settings_changed = true;
                                self.refresh_indicator_presentation();
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::MoveDown { index } => {
                            self.drawings.finish_edit();
                            let target = index.saturating_add(1);
                            if target < self.indicators.composition.panels.len()
                                && self.indicators.composition.move_panel(index, target)
                            {
                                result.settings_changed = true;
                                self.refresh_indicator_presentation();
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::Close { index } => {
                            if self.close_panel_at_index(index) {
                                result.settings_changed = true;
                                self.refresh(ticker_store, Refresh::Configure);
                            }
                        }
                    },
                    KlineWidgetEvent::HorizontalWorldChanged(world) => {
                        self.jump_state = JumpState::Idle;
                        self.viewport.horizontal_world = world;
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::HorizontalOffsetChanged(offset) => {
                        self.jump_state = JumpState::Idle;
                        self.viewport.horizontal_world =
                            self.viewport.horizontal_world.with_offset(offset);
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::PlotWidthChanged(plot_width) => {
                        if self.viewport.plot_width == Some(plot_width) {
                            return ChartUpdate::default();
                        }

                        self.viewport.plot_width = Some(plot_width);
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::PrimaryAutoscaleDisabled => {
                        if self.viewport.primary.disable() {
                            self.render_invalidation.invalidate();
                        }
                    }
                    KlineWidgetEvent::PrimaryAutoscaleToggled => {
                        if self.indicators.composition.primary_panel_id().is_some()
                            && self
                                .viewport
                                .toggle_primary_autoscale(&self.indicators.composition)
                        {
                            self.render_invalidation.invalidate();
                        }
                    }
                    KlineWidgetEvent::PrimaryScaleModeCycleRequested => {
                        self.drawings.finish_edit();
                        if let Some(primary_panel_id) =
                            self.indicators.composition.primary_panel_id()
                            && let Some(panel) = self.indicators.composition.panel(primary_panel_id)
                            && !panel.uses_multi_source()
                        {
                            let next_scale = match panel.preferred_scale {
                                PanelScaleMode::Absolute => PanelScaleMode::Logarithmic,
                                PanelScaleMode::Logarithmic => PanelScaleMode::PercentFromBase,
                                PanelScaleMode::PercentFromBase => PanelScaleMode::Absolute,
                                PanelScaleMode::FitVisible
                                | PanelScaleMode::FitVisibleIncludeZero => PanelScaleMode::Absolute,
                            };

                            if self
                                .indicators
                                .composition
                                .set_panel_preferred_scale(primary_panel_id, next_scale)
                            {
                                self.viewport.primary.reset();
                                result.settings_changed = true;
                                self.refresh_indicator_presentation();
                                self.render_invalidation.invalidate();
                            }
                        }
                    }
                    KlineWidgetEvent::TickerSettings(ticker) => {
                        let is_base_ticker = ticker == self.data.base_ticker();
                        self.change_settings_target(ticker_store, |inspector| {
                            if is_base_ticker {
                                inspector.open_candlestick();
                            } else {
                                inspector.open_series(ticker);
                            }
                        });
                    }
                    KlineWidgetEvent::FootprintSettings => {
                        self.change_settings_target(ticker_store, InspectorState::open_footprint);
                    }
                    KlineWidgetEvent::TickerVisibilityToggled(ticker_info) => {
                        let command = if ticker_info == self.data.base_ticker() {
                            ChartCommand::SetCandlestickVisible {
                                visible: !self.options.candlestick.visible,
                            }
                        } else {
                            ChartCommand::ToggleComparisonVisibility { ticker_info }
                        };
                        result = self.apply_command(command, ticker_store);
                    }
                    KlineWidgetEvent::FootprintsVisibilityToggled => {
                        result = self.apply_command(
                            ChartCommand::SetFootprintVisible {
                                visible: !self.options.footprint.visible,
                            },
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::IndicatorSettings(id) => {
                        if let Some(indicator) = self.indicator_kind(id) {
                            self.change_settings_target(ticker_store, |inspector| {
                                inspector.open_indicator(id, indicator);
                            });
                        }
                    }
                    KlineWidgetEvent::IndicatorVisibilityToggled(id) => {
                        result = self.apply_command(
                            ChartCommand::indicator_style(IndicatorStyleCommand::ToggleVisibility(
                                id,
                            )),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::IndicatorRemove(id) => {
                        result =
                            self.apply_command(ChartCommand::RemoveIndicator(id), ticker_store);
                    }
                    KlineWidgetEvent::TickerRemove(ticker) if ticker != self.data.base_ticker() => {
                        result = self.apply_command(
                            ChartCommand::RemoveTicker {
                                ticker_info: ticker,
                            },
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::TickerRemove(_ticker) => {}
                    KlineWidgetEvent::XAxisDoubleClick => self.return_to_live(ticker_store),
                    KlineWidgetEvent::DeletePressed => {
                        let update = self.drawings.update(
                            drawing::Event::Tools(DrawingMessage::DeleteSelectedDrawing),
                            &mut chart_settings.drawing,
                        );
                        self.apply_drawing_update(update);
                    }
                }
                self.reconcile_settings_target(ticker_store);
            }
        }
        self.prepare_visible_trade_profile();
        result
    }

    pub fn view<'a>(
        &'a self,
        timezone: data::UserTimezone,
        pixel_ratio: PixelRatio,
        theme: &'a ThemeState,
        inspector_open: bool,
        crosshair: crate::widget::chart::CrosshairLink,
        fetch_coordinator: &'a FetchCoordinator,
    ) -> iced::Element<'a, Message> {
        let theme_accents = theme.accents();
        let chart: iced::Element<'_, Message> =
            if self.data.series().iter().all(|series| series.is_empty()) {
                iced::widget::center(iced::widget::text("Waiting for data...").size(16)).into()
            } else {
                let indicator_presentation = self
                    .indicator_presentation_context()
                    .with_rebuild_in_flight_ids(self.indicators.rebuild_in_flight_ids())
                    .with_pending_input_ids(self.indicators.pending_input_ids(
                        &self.data,
                        fetch_coordinator,
                        self.basis,
                    ));
                let trade_data_enabled = self.trade_data_enabled();
                let drawing_snapshot = self.drawings.tools.snapshot();
                let chart = KlineWidget::new(
                    &self.data,
                    self.basis,
                    &self.indicators.composition,
                    &self.indicators.instances,
                    indicator_presentation,
                    theme,
                )
                .with_crosshair_link(crosshair)
                .with_drawing_snapshot(drawing_snapshot)
                .with_candlestick_config(self.options.candlestick)
                .with_footprint_config(self.options.footprint)
                .with_trade_data_enabled(trade_data_enabled);
                let (chart, resolved_studies) = self.studies.configure_widget(
                    chart,
                    self.basis,
                    &self.data,
                    trade_data_enabled,
                );
                let chart = chart.with_legend_visibility(self.options.legend_visibility);

                let chart: iced::Element<'_, Message> = chart
                    .with_coordinate_state(self.viewport.horizontal_world, pixel_ratio)
                    .with_primary_viewport(self.viewport.primary)
                    .with_primary_scale_inverted(self.viewport.primary_scale_inverted)
                    .with_known_plot_width(self.viewport.plot_width)
                    .with_autoscale_plot_width_offset(self.autoscale_plot_width_offset())
                    .with_indicator_ranges(self.viewport.indicator_y_ranges.as_slice())
                    .with_timezone(timezone)
                    .with_version(crate::widget::chart::kline::SceneKey {
                        render_revision: self.render_invalidation.revision(),
                        runtime_revision: self.studies.runtime_revision(),
                        output_generation: self.data.output_generation(),
                        studies: resolved_studies.availability,
                        footprint: Default::default(),
                    })
                    .with_should_capture_escape(inspector_open || self.can_handle_escape())
                    .into();

                iced::widget::container(chart)
                    .width(iced::Length::Fill)
                    .height(iced::Length::Fill)
                    .padding(1)
                    .into()
            };

        let chart = {
            let chart_stack = iced::widget::Stack::new()
                .width(iced::Length::Fill)
                .height(iced::Length::Fill)
                .push(chart)
                .push(self.drawings.view(theme_accents).map(Message::Drawing));

            let fetch_activity = self.pending_fetch_lines(fetch_coordinator);
            let fetch_activity: Option<iced::Element<'_, Message>> = if fetch_activity.is_empty() {
                None
            } else {
                let mut lines = iced::widget::column![].spacing(2);
                for line in fetch_activity {
                    lines = lines.push(iced::widget::text(line).size(12));
                }

                Some(
                    iced::widget::row![
                        iced::widget::space::horizontal(),
                        iced::widget::opaque(
                            iced::widget::container(lines)
                                .style(style::chart_info_tooltip)
                                .padding([4, 8])
                        ),
                    ]
                    .padding(8)
                    .into(),
                )
            };

            let chart_stack = if let Some(fetch_activity) = fetch_activity {
                chart_stack.push(fetch_activity)
            } else {
                chart_stack
            };

            chart_stack.clip(true).into()
        };

        let sidebar = if self.has_settings_target() {
            self.contextual_settings_sidebar(theme_accents)
        } else if self.drawing_sidebar_visible {
            Some(
                self.drawings
                    .sidebar_view(&self.indicators.composition)
                    .map(Message::Drawing),
            )
        } else {
            None
        };
        let Some(sidebar) = sidebar else {
            return chart;
        };

        iced::widget::row![
            sidebar,
            iced::widget::rule::vertical(1.0).style(style::split_ruler),
            chart,
        ]
        .width(iced::Length::Fill)
        .height(iced::Length::Fill)
        .into()
    }

    pub(super) fn refresh_market(&mut self, store: &data::TickerStore, now: Instant) {
        self.refresh(store, Refresh::Market);
        self.redraw_data_if_due(now);
    }

    fn refresh(&mut self, ticker_store: &data::TickerStore, mode: Refresh) {
        let recenter = (mode == Refresh::Market)
            .then(|| self.panned_destination(ticker_store))
            .flatten();
        if let Some((tf, target, _)) = recenter {
            self.select_destination(ticker_store, tf, target);
        }
        let requirements = self.data_requirements();
        let paused_head = (mode == Refresh::Market)
            .then(|| {
                self.viewport.capture_paused_head(
                    self.basis,
                    &self.data,
                    self.indicators.instances.max_positive_output_offset(),
                )
            })
            .flatten();

        let changes = self.data.refresh(ticker_store, self.basis, requirements);
        let viewport_compensated = if let Some((_, _, center)) = recenter {
            self.apply_jump_position(center)
        } else {
            paused_head.is_some_and(|head| {
                self.viewport
                    .compensate_paused_head(head, self.basis, &self.data)
            })
        };
        if mode != Refresh::Market {
            self.reconcile_indicator_layout(mode == Refresh::Restore, ticker_store);
            self.prune_stale_indicator_y_ranges();
        }
        self.sync_tick_drawing_sequence();
        let studies_changed =
            self.studies
                .reconcile_kline_profiles(self.basis, &self.data, ticker_store);
        if mode == Refresh::Configure {
            self.settings_reconfigure_pending = false;
            self.studies
                .rebuild(self.basis, &self.data, UnixMs::now(), ticker_store);
        }

        if mode == Refresh::Market && !studies_changed && changes == Default::default() {
            return;
        }
        let invalidate_now =
            mode != Refresh::Market || changes.historical() || viewport_compensated;
        self.indicators
            .refresh_inputs(&mut self.data, self.basis, requirements.trades, changes);
        if invalidate_now {
            self.prepare_market_redraw();
        } else {
            self.render_invalidation.request_data_redraw();
        }
    }

    pub(super) fn maintain(
        &mut self,
        ts: Instant,
        ticker_store: &data::TickerStore,
    ) -> Option<ChartAction> {
        self.last_maintenance_at = ts;

        self.flush_settings_update(ticker_store);

        if self
            .studies
            .rebuild(self.basis, &self.data, UnixMs::now(), ticker_store)
        {
            self.render_invalidation.request_data_redraw();
        }
        self.redraw_data_if_due(ts);
        self.request_fetch_action(ticker_store)
            .map(ChartAction::RequestFetch)
    }

    pub fn rebuild_indicators(
        &mut self,
        fetch_coordinator: &FetchCoordinator,
    ) -> Option<iced::Task<Message>> {
        if let Some(job_id) = self.indicators.pending_rebuild_job() {
            self.complete_indicator_rebuild(job_id);
        }
        if self.settings_reconfigure_pending {
            return None;
        }

        let trade_data_enabled = self.trade_data_enabled();
        let worker = self.indicators.begin_full_rebuild(
            &self.data,
            fetch_coordinator,
            self.basis,
            trade_data_enabled,
        )?;
        self.refresh_indicator_presentation();
        self.render_invalidation.invalidate();
        Some(iced::Task::perform(worker, |job_id| {
            Message::IndicatorRebuildCompleted { job_id }
        }))
    }

    fn complete_indicator_rebuild(&mut self, job_id: u64) {
        let trade_data_enabled = self.trade_data_enabled();
        if self.indicators.complete_full_rebuild(
            &mut self.data,
            job_id,
            self.basis,
            trade_data_enabled,
        ) {
            self.render_invalidation.invalidate();
        }
        self.refresh_indicator_presentation();
    }

    fn request_settings_update(&mut self, policy: UpdatePolicy, ticker_store: &data::TickerStore) {
        match policy {
            UpdatePolicy::Redraw => self.render_invalidation.invalidate(),
            UpdatePolicy::DeferredReconfigure => self.settings_reconfigure_pending = true,
            UpdatePolicy::ImmediateReconfigure => {
                self.settings_reconfigure_pending = true;
                self.flush_settings_update(ticker_store);
            }
        }
    }

    fn flush_settings_update(&mut self, ticker_store: &data::TickerStore) {
        if std::mem::take(&mut self.settings_reconfigure_pending) {
            self.refresh(ticker_store, Refresh::Configure);
        }
    }

    pub fn pane_settings_view(
        &self,
        timezone: data::UserTimezone,
        fetcher: &FetchCoordinator,
    ) -> InspectorContent<'static, Message> {
        let jump_to_date = match self.basis {
            Basis::Time(timeframe) => Some(self.inspector.data.jump_view(
                timeframe,
                timezone,
                &self.jump_state,
            )),
            Basis::Tick(_) => None,
        };
        let history = match self.basis {
            Basis::Time(timeframe)
                if self.trade_data_enabled()
                    && crate::connector::fetcher::is_trade_fetch_enabled() =>
            {
                let ticker = self.data.base_ticker();
                let active_fetch = match (self.options.trade_history, &self.manual_history) {
                    (TradeHistoryMode::Automatic, _)
                        if fetcher.owns_trade_fetch(ticker, self.trade_request) =>
                    {
                        fetcher.trade_fetch_progress(ticker, None)
                    }
                    (TradeHistoryMode::Manual, ManualHistory::Loading { windows, .. }) => {
                        fetcher.trade_fetch_progress(ticker, Some(windows))
                    }
                    _ => None,
                };
                Some(self.inspector.data.history_view(
                    timeframe,
                    timezone,
                    self.options.trade_history,
                    &self.manual_history,
                    active_fetch,
                ))
            }
            _ => None,
        };
        super::settings::kline_cfg_view(
            self.trade_data_enabled(),
            self.options.legend_visibility,
            self.trade_data_setting_lock_reason(),
            jump_to_date,
            history,
        )
    }

    pub fn indicator_browser_view<'a>(
        &'a self,
        catalog: &'a manifest::State,
    ) -> iced::Element<'a, Message> {
        self.indicator_browser
            .view(self, catalog)
            .map(Message::IndicatorBrowser)
    }

    pub fn indicator_browser_go_back(&mut self) -> bool {
        self.indicator_browser.go_back()
    }

    pub fn indicator_browser_title(&self) -> &'static str {
        self.indicator_browser.title()
    }

    pub fn indicator_browser_focus_id(&self) -> iced::widget::Id {
        self.indicator_browser.search_box_id()
    }

    pub fn indicator_kind(&self, id: IndicatorInstanceId) -> Option<IndicatorId> {
        self.indicators.indicator_kind(id)
    }

    pub(super) fn preserve_indicator_browser_state_from(&mut self, source: &Self) {
        self.indicator_browser = source.indicator_browser.clone();
    }

    fn autoscale_plot_width_offset(&self) -> f32 {
        let width = if self.has_settings_target() {
            SETTINGS_SIDEBAR_WIDTH
        } else if self.drawing_sidebar_visible {
            self.drawings.tools.sidebar_width()
        } else {
            return 0.0;
        };
        (width - DrawingTools::compact_sidebar_width()).max(0.0)
    }

    fn has_settings_target(&self) -> bool {
        self.inspector.has_contextual_target()
    }

    pub fn base_ticker_info(&self) -> TickerInfo {
        self.data.base_ticker()
    }

    pub fn series(&self) -> &[KlineSeries] {
        self.data.series()
    }

    pub fn studies(&self) -> impl Iterator<Item = KlineStudy> + Clone + '_ {
        self.studies.active()
    }

    pub fn basis(&self) -> Basis {
        self.basis
    }

    pub fn selected_indicators(&self) -> Vec<IndicatorInstanceId> {
        self.indicators.selected_indicators()
    }

    pub fn last_maintenance_at(&self) -> Instant {
        self.last_maintenance_at
    }

    pub fn tick_multiplier(&self) -> TickMultiplier {
        self.data.tick_multiplier()
    }

    fn contextual_settings_sidebar(
        &self,
        theme_accents: ThemeAccents,
    ) -> Option<iced::Element<'_, Message>> {
        let title = self
            .inspector
            .contextual_title(self.settings_view_context())?;

        let back = iced::widget::button(style::icon_text(style::Icon::Return, 14))
            .on_press(Message::CloseContextualSettings)
            .style(|theme, status| style::button::transparent(theme, status, false));

        let header = iced::widget::row![
            crate::widget::text::section(title)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(iced::Length::Fill),
            back,
        ]
        .align_y(iced::Alignment::Center)
        .spacing(8);

        Some(
            iced::widget::container(iced::widget::column![
                header,
                iced::widget::rule::horizontal(1.0).style(style::split_ruler),
                iced::widget::responsive(move |size| {
                    let Some((tab, body)) = self
                        .inspector
                        .contextual_content(self.settings_view_context(), theme_accents)
                    else {
                        return iced::widget::column![].into();
                    };
                    let footer = self
                        .inspector
                        .footer_view(self.settings_view_context(), tab);
                    let footer_height = footer.as_ref().map_or(0.0, |(height, _)| *height);
                    let mut content = iced::widget::column![InspectorBody::view(
                        body,
                        (size.height - footer_height).max(0.0),
                    )];
                    if let Some((height, footer)) = footer {
                        content = content.push(InspectorFooter::view(footer, height));
                    }
                    content.into()
                }),
            ])
            .width(SETTINGS_SIDEBAR_WIDTH)
            .height(iced::Length::Fill)
            .padding([4, 8])
            .style(style::chart_sidebar_container)
            .into(),
        )
    }

    fn can_handle_escape(&self) -> bool {
        self.inspector.has_open_picker()
            || self.has_settings_target()
            || self.inspector.is_confirming_reset()
            || self.drawings.tools.can_handle_escape()
    }

    fn change_settings_target(
        &mut self,
        ticker_store: &data::TickerStore,
        change: impl FnOnce(&mut InspectorState),
    ) {
        self.flush_settings_update(ticker_store);
        change(&mut self.inspector);
        self.render_invalidation.invalidate();
    }

    fn close_contextual_settings(&mut self) -> bool {
        if !self.has_settings_target() {
            return false;
        }
        self.inspector.close_contextual_settings();
        self.render_invalidation.invalidate();
        true
    }

    pub fn go_back(&mut self) -> bool {
        self.inspector.dismiss_picker()
            || self.inspector.dismiss_reset_confirmation()
            || self.close_contextual_settings()
    }

    pub fn left_sidebar_visible(&self) -> bool {
        self.has_settings_target() || self.drawing_sidebar_visible
    }

    fn sync_comparison_sources(&mut self) {
        let was_multi_source = self.indicators.composition.primary_uses_multi_source();
        let selected_tickers = self.data.selected_tickers();
        self.indicators
            .composition
            .sync_comparison_sources(self.data.base_ticker(), &selected_tickers);
        if was_multi_source
            && !self.indicators.composition.primary_uses_multi_source()
            && self
                .indicators
                .composition
                .restore_primary_scale_after_comparisons()
        {
            self.viewport.primary.reset();
        }
    }

    fn remove_ticker(&mut self, ticker_info: TickerInfo) -> bool {
        if ticker_info == self.data.base_ticker() || !self.data.remove_ticker(ticker_info) {
            return false;
        }

        self.sync_comparison_sources();

        true
    }

    fn indicator_presentation_context(&self) -> IndicatorPresentationContext {
        self.indicators.presentation_context()
    }

    fn indicator_history_requirement(
        &self,
        active_indicators: &[IndicatorInstanceId],
        visible_points: u64,
        offset: f32,
    ) -> persisted::IndicatorHistoryRequirement {
        let reference_time = match self.basis {
            Basis::Time(timeframe) => self
                .data
                .base_series()
                .filter(|series| !series.is_empty())
                .and_then(|_| visible_window(self.data.series(), offset, timeframe, visible_points))
                .map(|(start, _)| start)
                .unwrap_or_else(|| {
                    UnixMs::now()
                        .floor_to(timeframe)
                        .saturating_sub(visible_points.saturating_mul(timeframe.to_milliseconds()))
                }),
            Basis::Tick(_) => UnixMs::now(),
        };
        self.indicators
            .history_requirement(active_indicators, self.basis, reference_time)
    }

    fn prepare_market_redraw(&mut self) {
        self.render_invalidation.invalidate_data();
        let enabled = self.trade_data_enabled();
        self.indicators
            .preview_clean(&mut self.data, self.basis, enabled);
        self.refresh_indicator_presentation();
        self.prepare_visible_trade_profile();
    }

    fn reconcile_indicator_layout(&mut self, rebuild_all: bool, ticker_store: &data::TickerStore) {
        self.sync_comparison_sources();
        let _ = self.indicators.reconcile_attached_indicator_placements();
        let active_indicators = self.indicators.selected_indicators();
        self.configure_indicator_runtimes(&active_indicators, rebuild_all);
        self.studies
            .configure_caches(self.basis, &mut self.data, ticker_store);
    }

    fn configure_indicator_runtimes(
        &mut self,
        active_indicators: &[IndicatorInstanceId],
        rebuild_all: bool,
    ) {
        let changed_indicator_ids = self
            .data
            .configure_indicators(&self.indicators.instances, active_indicators);
        self.indicators.retain_dirty_for(active_indicators);
        if rebuild_all {
            self.indicators
                .mark_rebuild_pending(IndicatorRebuildReason::IndicatorStructureChanged);
        }
        for id in changed_indicator_ids {
            let reason = self
                .indicators
                .rebuild_reason(id)
                .unwrap_or(IndicatorRebuildReason::IndicatorStructureChanged);
            self.indicators
                .mark_with_dependents(&self.data, &[id], reason);
        }
    }

    fn refresh_indicator_presentation(&mut self) {
        let trade_data_enabled = self.trade_data_enabled();
        self.indicators
            .refresh_presentation(&self.data, self.basis, trade_data_enabled);
    }

    fn reconcile_settings_target(&mut self, ticker_store: &data::TickerStore) {
        let was_open = self.has_settings_target();
        self.with_settings_context(|inspector, context| {
            inspector.reconcile_missing_target(context)
        });
        if was_open && !self.has_settings_target() {
            self.flush_settings_update(ticker_store);
            self.render_invalidation.invalidate();
        }
    }

    fn settings_view_context(&self) -> SettingsContext<'_> {
        SettingsContext {
            basis: self.basis,
            options: &self.options,
            data: &self.data,
            indicators: &self.indicators,
            studies: &self.studies,
            trade_data_enabled: self.trade_data_enabled(),
        }
    }

    fn with_settings_context<R>(
        &mut self,
        update: impl for<'a> FnOnce(&mut InspectorState, &SettingsContext<'a>) -> R,
    ) -> R {
        let trade_data_enabled = self.trade_data_enabled();
        let context = SettingsContext::new(
            self.basis,
            &self.options,
            &self.data,
            &self.indicators,
            &self.studies,
            trade_data_enabled,
        );
        update(&mut self.inspector, &context)
    }

    pub fn handle_escape(&mut self) -> bool {
        if self.go_back() {
            return true;
        }

        let update = self.drawings.handle_escape();
        if matches!(update, DrawingUpdate::None) {
            return false;
        }

        self.apply_drawing_update(update);
        true
    }

    fn reconcile_data_requirements(&mut self, previous: DataRequirements) {
        let current = self.data_requirements();
        if !current.trades || !self.basis.is_time() {
            self.manual_history = ManualHistory::Idle;
        }
        if previous.trades != current.trades {
            self.indicators.mark_for_inputs(
                &self.data,
                &[
                    IndicatorInputSource::Trades,
                    IndicatorInputSource::DirectionalVolume,
                ],
                IndicatorRebuildReason::TradeDataModeChanged,
            );
        }
    }

    fn sync_tick_drawing_sequence(&mut self) {
        let sequence_id = self
            .data
            .base_series()
            .and_then(|series| series.tick_drawing_sequence());
        if self.drawings.tools.sync_tick_sequence(sequence_id) {
            self.drawings.clear_history();
        }
    }

    fn redraw_data_if_due(&mut self, now: Instant) {
        if self.render_invalidation.data_redraw_due(now) {
            self.prepare_market_redraw();
        }
    }

    fn prepare_visible_trade_profile(&mut self) {
        if !self.studies.active().any(|study| {
            study.visible()
                && study.source() == data::chart::kline::StudyDataSource::Trades
                && study.volume_profile_schedule()
                    == Some(data::chart::kline::VolumeProfileSchedule::VisibleRange)
        }) {
            return;
        }
        let (Basis::Time(_), Some(width)) = (self.basis, self.viewport.plot_width) else {
            return;
        };
        let Some(axis) = XAxis::for_series(self.basis, self.data.series()) else {
            return;
        };
        let Some(data_bounds) = axis.data_bounds(self.data.series()) else {
            return;
        };
        let (left, right, _) = axis.visible_window(
            data_bounds,
            self.indicators.instances.max_positive_output_offset(),
            self.viewport.horizontal_world,
            width,
        );
        if let (Some(earliest), Some(latest)) =
            (axis.time_from_unit(left), axis.time_from_unit(right))
        {
            self.data.prepare_trade_price_distribution(earliest, latest);
        }
    }

    fn effective_offset(&self, world_offset: f32) -> f32 {
        world_offset + self.indicators.instances.max_positive_output_offset() as f32
    }

    fn visible_offset(&self) -> f32 {
        self.viewport.plot_width.map_or(0.0, |_| {
            self.effective_offset(self.viewport.horizontal_world.offset())
        })
    }

    fn visible_time_window(&self, timeframe: exchange::Timeframe) -> Option<(UnixMs, UnixMs)> {
        let offset = self.visible_offset();
        visible_window(self.data.series(), offset, timeframe, self.visible_points())
    }

    pub fn collect_active_fetch_keys(&self, keys: &mut rustc_hash::FxHashSet<FetchKey>) {
        fn insert_kline(
            keys: &mut rustc_hash::FxHashSet<FetchKey>,
            ticker: TickerInfo,
            timeframe: exchange::Timeframe,
            include_m1: bool,
        ) {
            keys.insert(FetchKey::Kline { ticker, timeframe });
            if include_m1 && timeframe != exchange::Timeframe::M1 {
                keys.insert(FetchKey::Kline {
                    ticker,
                    timeframe: exchange::Timeframe::M1,
                });
            }
        }

        let ticker = self.data.base_ticker();
        if let JumpState::Queued(demand) | JumpState::Pending(demand) = self.jump_state {
            keys.insert(demand.key);
        }
        if let Basis::Time(timeframe) = self.basis {
            for series in self.data.series() {
                insert_kline(keys, series.ticker_info, timeframe, true);
            }
            let requirements = self.data_requirements();
            if requirements.open_interest {
                keys.insert(FetchKey::OpenInterest { ticker, timeframe });
            }
            if requirements.trades && crate::connector::fetcher::is_trade_fetch_enabled() {
                keys.insert(FetchKey::Trades { ticker });
            }
        }
        if let Some(timeframe) = self.studies.profile_kline_timeframe(self.basis, &self.data) {
            insert_kline(keys, ticker, timeframe, !self.basis.is_time());
        }
    }

    fn pending_trades(&self, fetcher: &FetchCoordinator) -> Option<usize> {
        let key = FetchKey::Trades {
            ticker: self.data.base_ticker(),
        };
        match (self.options.trade_history, &self.manual_history) {
            (TradeHistoryMode::Automatic, _)
                if fetcher.owns_trade_fetch(key.ticker(), self.trade_request) =>
            {
                fetcher.pending_activity(key, None)
            }
            (_, ManualHistory::Loading { windows, .. }) => {
                fetcher.pending_activity(key, Some(windows))
            }
            _ => None,
        }
    }

    fn pending_fetch_lines(&self, fetcher: &FetchCoordinator) -> Vec<String> {
        let jump = match self.jump_state {
            JumpState::Pending(demand) => Some(demand),
            _ => None,
        };
        let now = UnixMs::now();
        let mut has_klines = false;
        let mut has_oi = false;
        for demand in self
            .viewport_demands
            .iter()
            .copied()
            .chain(jump)
            .flat_map(|d| d.with_live_tail(now))
        {
            let pending = match demand.key {
                FetchKey::Kline { .. } => &mut has_klines,
                FetchKey::OpenInterest { .. } => &mut has_oi,
                FetchKey::Trades { .. } => continue,
            };
            if !*pending {
                let range = [(demand.from, demand.to)];
                *pending = fetcher.pending_activity(demand.key, Some(&range)).is_some();
            }
        }

        let mut lines = Vec::with_capacity(3);
        if has_klines {
            lines.push("Fetching Klines...".to_string());
        }
        if let Some(fetched) = self.pending_trades(fetcher) {
            lines.push(format!("Fetching Trades... {fetched} fetched"));
        }
        if has_oi {
            lines.push("Fetching Open Interest...".to_string());
        }
        lines
    }

    pub(in crate::screen::dashboard) fn collect_trade_history(
        &mut self,
        store: &data::TickerStore,
        fetcher: &mut FetchCoordinator,
        visible: bool,
        demands: &mut crate::connector::market::MaintenanceDemands,
    ) {
        let Basis::Time(timeframe) = self.basis else {
            return;
        };
        if !self.trade_data_enabled() || !crate::connector::fetcher::is_trade_fetch_enabled() {
            self.manual_history = ManualHistory::Idle;
            return;
        }
        let ticker = self.data.base_ticker();
        let key = FetchKey::Trades { ticker };
        if self.options.trade_history == TradeHistoryMode::Manual {
            let ManualHistory::Loading {
                windows,
                requested_at,
            } = &self.manual_history
            else {
                return;
            };
            if fetcher.pending_activity(key, Some(windows)).is_none() {
                match fetcher.manual_trade_gaps(store, ticker, windows, *requested_at) {
                    Err(error) => {
                        self.manual_history = ManualHistory::Failed(error);
                        return;
                    }
                    Ok(gaps) if gaps.is_empty() => {
                        self.manual_history = ManualHistory::Idle;
                        return;
                    }
                    Ok(gaps) => demands.trade_gaps.extend(gaps),
                }
            }
            demands
                .trade_interests
                .push(crate::connector::fetcher::TradeInterest {
                    pane: self.trade_request,
                    ticker,
                    windows: windows.clone(),
                });
            return;
        }

        let mut windows = Vec::new();
        if visible {
            windows.extend(self.fetch_plan_input(store).trade_demand(ticker));
            if let Some((start, end)) = self.visible_time_window(timeframe) {
                let bounds = (
                    start.floor_to(timeframe),
                    end.floor_to(timeframe).offset_by_timeframe(timeframe, 1),
                );
                let now = UnixMs::now();
                for (from, end) in self.studies.bounded_trade_windows(bounds) {
                    let to = end.min(now);
                    if from < to {
                        windows.push((from, to));
                    }
                }
            }
        }
        demands.trade_gaps.extend(
            windows
                .iter()
                .map(|&(from, to)| FetchDemand { key, from, to }),
        );
        demands
            .trade_interests
            .push(crate::connector::fetcher::TradeInterest {
                pane: self.trade_request,
                ticker,
                windows,
            });
    }

    pub(in crate::screen::dashboard) fn cancel_jump(&mut self) {
        self.jump_state = JumpState::Idle;
    }

    fn panned_destination(&self, store: &data::TickerStore) -> Option<(Timeframe, UnixMs, UnixMs)> {
        let Basis::Time(tf) = self.basis else {
            return None;
        };
        let (start, end) = self.data.candle_bounds()?;
        let (left, right) = self.visible_time_window(tf)?;
        if right >= start && left < end {
            return None;
        }
        let target = store.candle_in_window(
            self.data.base_ticker(),
            tf,
            left.floor_to(tf),
            right.floor_to(tf).offset_by_timeframe(tf, 1),
        )?;
        Some((tf, target, self.visible_center_time()?))
    }

    fn return_to_live(&mut self, store: &data::TickerStore) {
        if self.options.trade_history == TradeHistoryMode::Automatic {
            self.trade_request = uuid::Uuid::new_v4();
        }
        self.cancel_jump();
        self.data.select_history(None);
        self.viewport.horizontal_world = HorizontalWorld::new(
            DEFAULT_HORIZONTAL_SPACING_PX,
            DEFAULT_HORIZONTAL_OFFSET_UNITS,
        );
        self.refresh(store, Refresh::Configure);
        self.render_invalidation.invalidate();
    }

    fn queue_jump(&mut self, store: &data::TickerStore, timeframe: Timeframe, time: UnixMs) {
        let target = time.floor_to(timeframe);
        let ticker = self.data.base_ticker();
        if target == UnixMs::now().floor_to(timeframe) && self.basis == Basis::Time(timeframe) {
            self.return_to_live(store);
        } else if store.has_candle(ticker, timeframe, target) {
            self.show_destination(store, timeframe, target);
        } else {
            self.jump_state = JumpState::Queued(FetchDemand {
                key: FetchKey::Kline { ticker, timeframe },
                from: target,
                to: target.offset_by_timeframe(timeframe, 1),
            });
        }
    }

    fn show_destination(
        &mut self,
        store: &data::TickerStore,
        timeframe: Timeframe,
        target: UnixMs,
    ) {
        if self.options.trade_history == TradeHistoryMode::Automatic {
            self.trade_request = uuid::Uuid::new_v4();
        }
        if self.basis != Basis::Time(timeframe) {
            self.set_basis(Basis::Time(timeframe));
        }
        self.select_destination(store, timeframe, target);
        self.refresh(store, Refresh::Configure);
        self.apply_jump_position(target);
        self.jump_state = JumpState::Idle;
    }

    fn select_destination(
        &mut self,
        store: &data::TickerStore,
        timeframe: Timeframe,
        target: UnixMs,
    ) {
        let live = store
            .candles(
                self.data.base_ticker(),
                timeframe,
                data::store::CandleSelection::Live,
            )
            .is_some_and(|bars| {
                bars.bounds().0 <= target
                    && target < bars.bounds().1
                    && bars.bounds().1 >= UnixMs::now().floor_to(timeframe)
            });
        self.data.select_history((!live).then_some(target));
    }

    fn jump_window(&self, timeframe: Timeframe, target: UnixMs) -> (UnixMs, UnixMs) {
        let count = self.visible_points().max(2);
        let dt = timeframe.to_milliseconds();
        let span = dt.saturating_mul(count);
        let left = target.saturating_sub(dt.saturating_mul(count / 2));
        let history = self.indicators.history_requirement(
            &self.selected_indicators(),
            Basis::Time(timeframe),
            left,
        );
        let start = left.saturating_sub(span.max(history.warmup_bars().saturating_mul(dt)));
        let from = history
            .history_start()
            .map_or(start, |anchor| start.min(anchor.floor_to(timeframe)));
        (
            from,
            target.offset_by_timeframe(timeframe, (count.div_ceil(2)) as i64),
        )
    }

    fn visible_center_time(&self) -> Option<UnixMs> {
        let Basis::Time(timeframe) = self.basis else {
            return None;
        };
        let axis = XAxis::for_series(self.basis, self.data.series())?;
        let (_, end) = axis.data_bounds(self.data.series())?;
        let center =
            end.saturating_add((self.visible_offset() - self.center_offset()).round() as i64);
        Some(axis.time_from_unit(center)?.floor_to(timeframe))
    }

    fn center_offset(&self) -> f32 {
        let spacing = self.viewport.horizontal_world.spacing();
        let visible_units = self.viewport.plot_width.map_or_else(
            || self.visible_points() as f32,
            |w| (w.max(1.0) / spacing).max(1.0),
        );
        (visible_units - 1.0) / 2.0
    }

    fn horizontal_offset_for_center(&self, target: UnixMs) -> Option<f32> {
        let axis = XAxis::for_series(self.basis, self.data.series())?;
        let (_, end) = axis.data_bounds(self.data.series())?;
        let effective_max =
            end.saturating_add(self.indicators.instances.max_positive_output_offset());
        Some(
            axis.unit_from_time(target).saturating_sub(effective_max) as f32 + self.center_offset(),
        )
    }

    fn apply_jump_position(&mut self, target: UnixMs) -> bool {
        let Some(offset) = self.horizontal_offset_for_center(target) else {
            return false;
        };
        self.viewport.horizontal_world = self.viewport.horizontal_world.with_offset(offset);
        self.viewport.reset_autoscale();
        self.render_invalidation.invalidate();
        true
    }

    pub(in crate::screen::dashboard) fn maintain_jump(
        &mut self,
        store: &data::TickerStore,
        fetcher: &mut FetchCoordinator,
        tasks: &mut Vec<iced::Task<crate::connector::fetcher::FetchEvent>>,
    ) {
        use crate::connector::fetcher::KlineRangeStatus;
        let (JumpState::Queued(demand) | JumpState::Pending(demand)) = self.jump_state else {
            return;
        };
        let FetchKey::Kline { ticker, timeframe } = demand.key else {
            return;
        };
        if ticker != self.data.base_ticker() {
            self.cancel_jump();
            return;
        }
        let target = demand.from;
        if store.has_candle(ticker, timeframe, target) {
            self.show_destination(store, timeframe, target);
            return;
        }
        if matches!(self.jump_state, JumpState::Queued(_))
            && fetcher.kline_range_status(ticker, timeframe, target) == KlineRangeStatus::Idle
        {
            let (from, to) = self.jump_window(timeframe, target);
            tasks.push(fetcher.dispatch(
                store,
                [FetchDemand {
                    key: demand.key,
                    from,
                    to,
                }],
            ));
        }

        self.jump_state = match fetcher.kline_range_status(ticker, timeframe, target) {
            KlineRangeStatus::Pending => JumpState::Pending(demand),
            KlineRangeStatus::Failed => {
                JumpState::Failed("Failed to load candles. Try again shortly.")
            }
            KlineRangeStatus::Idle => {
                JumpState::Failed("Candle unavailable for this time. Try again later.")
            }
        };
    }

    fn fetch_plan_input<'a>(&'a self, store: &'a data::TickerStore) -> FetchPlanInput<'a> {
        self.fetch_plan_at(store, self.visible_offset())
    }

    fn fetch_plan_at<'a>(
        &'a self,
        store: &'a data::TickerStore,
        horizontal_offset: f32,
    ) -> FetchPlanInput<'a> {
        let visible_points = self.visible_points();
        let base_ticker = self.data.base_ticker();
        let requirements = self.data_requirements();
        FetchPlanInput {
            basis: self.basis,
            horizontal_offset,
            historical: self.data.history_target().is_some(),
            base_ticker,
            series: self.data.series(),
            ticker_store: store,
            open_interest_required: requirements.open_interest,
            trade_data_required: requirements.trades,
            trade_fetch_enabled: crate::connector::fetcher::is_trade_fetch_enabled(),
            visible_points,
            history_requirement: self.indicator_history_requirement(
                &self.selected_indicators(),
                visible_points,
                horizontal_offset,
            ),
            now: UnixMs::now(),
        }
    }

    fn batches_to_demands(
        &self,
        batches: impl IntoIterator<Item = (FetchRange, Vec<TickerInfo>)>,
    ) -> Vec<FetchDemand> {
        let mut demands = Vec::new();
        for (range, tickers) in batches {
            for ticker in tickers {
                match range {
                    FetchRange::Kline(from, to) => {
                        if let Basis::Time(timeframe) = self.basis {
                            demands.push(FetchDemand {
                                key: FetchKey::Kline { ticker, timeframe },
                                from,
                                to,
                            });
                        }
                    }
                    FetchRange::ProfileKline {
                        timeframe,
                        from,
                        to,
                    } => {
                        demands.push(FetchDemand {
                            key: FetchKey::Kline { ticker, timeframe },
                            from,
                            to,
                        });
                    }
                    FetchRange::OpenInterest { from, to } => {
                        if let Basis::Time(timeframe) = self.basis {
                            demands.push(FetchDemand {
                                key: FetchKey::OpenInterest { ticker, timeframe },
                                from,
                                to,
                            });
                        }
                    }
                }
            }
        }
        demands
    }

    fn request_fetch_action(
        &mut self,
        ticker_store: &data::TickerStore,
    ) -> Option<Vec<FetchDemand>> {
        let input = self.fetch_plan_input(ticker_store);
        let now = input.now;
        let batches = input.desired_fetch_batches();
        let window = match self.basis {
            Basis::Time(timeframe) => self.visible_time_window(timeframe),
            Basis::Tick(_) => None,
        };
        let study_ranges =
            self.studies
                .fetch_ranges(self.basis, &self.data, window, now, ticker_store);

        let demands = self.batches_to_demands(
            batches
                .into_iter()
                .map(|batch| (batch.range, batch.tickers))
                .chain(study_ranges),
        );

        self.viewport_demands.clone_from(&demands);
        // Market maintenance also fills the live end of the visible series.
        if let (Basis::Time(timeframe), Some((start, end))) = (self.basis, window)
            && start <= now
            && end >= now.floor_to(timeframe)
        {
            let from = start.floor_to(timeframe);
            self.viewport_demands
                .extend(self.data.series().iter().map(|series| FetchDemand {
                    key: FetchKey::Kline {
                        ticker: series.ticker_info,
                        timeframe,
                    },
                    from,
                    to: now,
                }));
        }
        (!demands.is_empty()).then_some(demands)
    }

    fn visible_points(&self) -> u64 {
        let Some(plot_width) = self.viewport.plot_width else {
            return 2;
        };

        let spacing = self.viewport.horizontal_world.spacing();
        let autoscale_plot_width = plot_width + self.autoscale_plot_width_offset();
        let visible_units = (autoscale_plot_width / spacing).max(1.0).ceil() as u64;
        visible_units.saturating_add(1).max(2)
    }

    fn prune_stale_indicator_y_ranges(&mut self) {
        let composition = &self.indicators.composition;
        self.viewport
            .indicator_y_ranges
            .retain(|panel_id| composition.panel(panel_id).is_some());
    }

    fn set_basis(&mut self, basis: Basis) {
        self.drawings.finish_edit();
        self.jump_state = JumpState::Idle;
        self.viewport_demands.clear();
        if let Basis::Time(timeframe) = basis {
            self.inspector.data.on_timeframe_changed(timeframe);
        }
        let previous_basis = self.basis;
        let basis_changed = previous_basis != basis;
        if basis_changed {
            self.drawings.clear_history();
        }
        self.drawings.revision = None;
        self.drawings.tools.set_basis(basis);
        if matches!(basis, Basis::Tick(_)) {
            let base_ticker = self.data.base_ticker();
            let secondary_tickers = self
                .data
                .selected_tickers()
                .into_iter()
                .filter(|ticker| *ticker != base_ticker)
                .collect::<Vec<_>>();
            for ticker in secondary_tickers {
                self.remove_ticker(ticker);
            }
        }
        self.basis = basis;
        self.studies.set_basis(basis);
        self.indicators
            .mark_rebuild_pending(IndicatorRebuildReason::BasisChanged);
    }

    fn close_panel_at_index(&mut self, index: usize) -> bool {
        self.drawings.finish_edit();
        let previous_requirements = self.data_requirements();

        let Some(panel) = self.indicators.composition.panels.get(index) else {
            return false;
        };
        if panel.id.is_main() {
            return false;
        }

        let panel_id = panel.id;
        let indicator_ids = panel
            .layers
            .iter()
            .filter_map(|layer| layer.source.indicator_output())
            .map(|output| output.instance_id)
            .fold(Vec::new(), |mut ids, id| {
                if !ids.contains(&id) {
                    ids.push(id);
                }
                ids
            });
        let mut indicator_removed = false;
        for id in indicator_ids {
            indicator_removed |= self.indicators.remove_indicator_instance(id);
        }
        let panel_removed = self.indicators.composition.panel(panel_id).is_some()
            && self.indicators.composition.remove_panel(panel_id);
        let changed = indicator_removed || panel_removed;

        if !changed {
            return false;
        }

        self.prune_drawings_for_removed_panels(vec![panel_id]);
        self.reconcile_data_requirements(previous_requirements);
        let _ = self.viewport.indicator_y_ranges.reset(panel_id);
        self.settings_reconfigure_pending = true;
        true
    }

    fn apply_browser_action(
        &mut self,
        command: ChartCommand,
        ticker_store: &data::TickerStore,
    ) -> ChartUpdate {
        self.apply_command(command, ticker_store)
    }

    fn apply_inspector_effect(
        &mut self,
        effect: InspectorEffect,
        ticker_store: &data::TickerStore,
    ) -> ChartUpdate {
        match effect {
            InspectorEffect::None => ChartUpdate::default(),
            InspectorEffect::Command(command) => self.apply_command(command, ticker_store),
            InspectorEffect::OpenUrl(url) => ChartUpdate::action(Action::OpenUrl(url)),
            InspectorEffect::ScrollWidgets(targets) => {
                ChartUpdate::action(Action::ScrollWidgets(targets))
            }
        }
    }

    pub fn apply_command(
        &mut self,
        command: ChartCommand,
        ticker_store: &data::TickerStore,
    ) -> ChartUpdate {
        let update = self.apply_command_inner(command, ticker_store);
        self.reconcile_settings_target(ticker_store);
        self.prepare_visible_trade_profile();
        update
    }

    fn apply_command_inner(
        &mut self,
        command: ChartCommand,
        ticker_store: &data::TickerStore,
    ) -> ChartUpdate {
        let mut request_fetch = false;
        let previous_requirements = self.data_requirements();
        let previous_panels = self
            .indicators
            .composition
            .panels
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>();

        let base = self.data.base_ticker();
        let shareable = match &command {
            ChartCommand::SetBasis(_)
            | ChartCommand::SetTradeDataEnabled(_)
            | ChartCommand::JumpToDate(_)
            | ChartCommand::SetTickMultiplier { .. }
            | ChartCommand::AddTicker { .. }
            | ChartCommand::RemoveTicker { .. }
            | ChartCommand::ToggleComparisonVisibility { .. }
            | ChartCommand::StudyInteraction(_) => false,
            ChartCommand::Study(StudyCommand::ToggleExpansion) => false,
            ChartCommand::SetSeriesColor { ticker_info, .. }
            | ChartCommand::SetSeriesLineWidth { ticker_info, .. }
            | ChartCommand::SetSeriesStrokeStyle { ticker_info, .. }
            | ChartCommand::ResetSeriesSettings { ticker_info } => *ticker_info == base,
            _ => true,
        };

        let policy = match command {
            ChartCommand::JumpToDate(raw_target) => {
                if let Basis::Time(timeframe) = self.basis {
                    self.queue_jump(ticker_store, timeframe, raw_target);
                }
                return ChartUpdate::default();
            }
            ChartCommand::SetBasis(basis) => {
                if let (Basis::Time(_), Basis::Time(tf)) = (self.basis, basis)
                    && (self.data.history_target().is_some()
                        || self
                            .viewport
                            .capture_paused_head(
                                self.basis,
                                &self.data,
                                self.indicators.instances.max_positive_output_offset(),
                            )
                            .is_some())
                    && let Some(center) = self.visible_center_time()
                {
                    self.queue_jump(ticker_store, tf, center);
                    return ChartUpdate::default();
                }
                self.data.select_history(None);
                self.viewport.horizontal_world = self
                    .viewport
                    .horizontal_world
                    .with_offset(DEFAULT_HORIZONTAL_OFFSET_UNITS);
                self.set_basis(basis);
                request_fetch = true;
                Some(UpdatePolicy::ImmediateReconfigure)
            }
            ChartCommand::SetTradeDataEnabled(enabled) => self
                .apply_trade_data_enabled(enabled)
                .then_some(UpdatePolicy::ImmediateReconfigure),
            ChartCommand::SetLegendVisibility(visibility) => self
                .apply_legend_visibility(visibility)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetCandlestickConfig { config } => {
                let changed = self.options.candlestick != config;
                self.options.candlestick = config;
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::ResetCandlestickSettings => {
                let default_style = self.options.candlestick.with_default_style();
                let config_changed = self.options.candlestick != default_style;
                let mark_changed = self.indicators.composition.reset_primary_mark();
                let ticker_info = self.data.base_ticker();
                let series_changed = self.data.reset_series_style(ticker_info);
                self.options.candlestick = default_style;
                (config_changed || mark_changed || series_changed).then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetCandlestickMark { mark } => self
                .indicators
                .composition
                .set_primary_mark(mark)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetCandlestickVisible { visible } => {
                let changed = self.options.candlestick.visible != visible;
                self.options.candlestick = self.options.candlestick.with_visible(visible);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetFootprintVisible { visible } => {
                let changed = self.options.footprint.visible != visible;
                self.options.footprint = self.options.footprint.with_visible(visible);
                changed.then_some(UpdatePolicy::DeferredReconfigure)
            }
            ChartCommand::SetFootprintClusterKind { kind } => {
                let changed = self.options.footprint.cluster_kind != kind;
                self.options.footprint = self.options.footprint.with_cluster_kind(kind);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetFootprintClusterScaling { scaling } => {
                let changed = self.options.footprint.cluster_scaling != scaling;
                self.options.footprint = self.options.footprint.with_cluster_scaling(scaling);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetFootprintImbalanceConfig { config } => {
                let changed = self.options.footprint.imbalance != config;
                self.options.footprint = self.options.footprint.with_imbalance(config);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetFootprintPocConfig { config } => {
                let changed = self.options.footprint.poc != config;
                self.options.footprint = self.options.footprint.with_poc(config);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::ResetFootprintSettings => {
                let default_options = self.options.footprint.with_default_options();
                let changed = self.options.footprint != default_options;
                self.options.footprint = default_options;
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetTickMultiplier { multiplier } => self
                .data
                .set_tick_multiplier(multiplier)
                .then_some(UpdatePolicy::ImmediateReconfigure),
            ChartCommand::AddIndicator(kind) => {
                let change = self.indicators.add_indicator(kind, self.basis, &self.data);
                let (policy, fetch) = change.apply(&mut self.indicators, &self.data);
                request_fetch = fetch;
                policy
            }
            ChartCommand::AddIndicatorOnSource {
                kind,
                input_id,
                source,
            } => {
                let change = self
                    .indicators
                    .add_indicator_on_source(kind, input_id, source, self.basis, &self.data);
                let (policy, fetch) = change.apply(&mut self.indicators, &self.data);
                request_fetch = fetch;
                policy
            }
            ChartCommand::RemoveIndicator(id) => {
                let change = self.indicators.remove_indicator(id);
                let (policy, fetch) = change.apply(&mut self.indicators, &self.data);
                request_fetch = fetch;
                policy
            }
            ChartCommand::Indicator(command) => {
                let change = self.indicators.apply(command);
                let (policy, fetch) = change.apply(&mut self.indicators, &self.data);
                request_fetch = fetch;
                policy
            }
            ChartCommand::Study(command) => self
                .studies
                .apply(command, self.basis, self.trade_data_enabled())
                .policy(),
            ChartCommand::StudyInteraction(event) => {
                self.studies
                    .apply_interaction(event, self.basis, &self.data);
                self.studies
                    .rebuild(self.basis, &self.data, UnixMs::now(), ticker_store);
                Some(UpdatePolicy::Redraw)
            }
            ChartCommand::ToggleComparisonVisibility { ticker_info } => self
                .indicators
                .composition
                .toggle_comparison_visibility(ticker_info)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetSeriesColor { ticker_info, color } => self
                .data
                .set_series_color(ticker_info, color)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetSeriesLineWidth { ticker_info, width } => self
                .data
                .set_series_line_width(ticker_info, width)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetSeriesStrokeStyle {
                ticker_info,
                stroke_style,
            } => self
                .data
                .set_series_stroke_style(ticker_info, stroke_style)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::ResetSeriesSettings { ticker_info } => self
                .data
                .reset_series_style(ticker_info)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::AddTicker { ticker_info } => {
                let changed = ticker_info != self.data.base_ticker()
                    && self.data.add_ticker(ticker_info, self.basis);
                changed.then_some(UpdatePolicy::ImmediateReconfigure)
            }
            ChartCommand::RemoveTicker { ticker_info } => self
                .remove_ticker(ticker_info)
                .then_some(UpdatePolicy::ImmediateReconfigure),
        };

        self.reconcile_data_requirements(previous_requirements);
        let removed_panels = previous_panels
            .into_iter()
            .filter(|panel_id| self.indicators.composition.panel(*panel_id).is_none())
            .collect();
        self.prune_drawings_for_removed_panels(removed_panels);

        let Some(policy) = policy else {
            return ChartUpdate::default();
        };
        self.request_settings_update(policy, ticker_store);
        if policy != UpdatePolicy::ImmediateReconfigure {
            self.refresh_indicator_presentation();
        }

        let demands = if request_fetch && policy == UpdatePolicy::ImmediateReconfigure {
            self.request_fetch_action(ticker_store).unwrap_or_default()
        } else {
            Vec::new()
        };
        ChartUpdate {
            demands,
            settings_changed: shareable,
            ..ChartUpdate::default()
        }
    }

    fn sync_studies(
        &mut self,
        settings: &studies::StudySettings,
        ticker_store: &data::TickerStore,
    ) -> Option<Vec<FetchDemand>> {
        let requirements = self.data_requirements();
        let policy = self
            .studies
            .configure(settings.clone(), self.basis)
            .policy()?;
        self.reconcile_data_requirements(requirements);
        self.request_settings_update(policy, ticker_store);
        self.prepare_visible_trade_profile();
        if policy == UpdatePolicy::ImmediateReconfigure {
            self.request_fetch_action(ticker_store)
        } else {
            None
        }
    }

    pub fn drawing_tool_state(&self) -> DrawingToolState {
        self.drawings.tool_state()
    }

    pub fn sync_drawing_tool_state(&mut self, state: DrawingToolState) {
        if self.drawings.sync_tool_state(state) {
            self.render_invalidation.invalidate();
        }
    }

    fn apply_drawing_update(&mut self, update: DrawingUpdate) {
        if update.should_bump() {
            self.render_invalidation.invalidate();
        }
    }

    fn apply_trade_data_enabled(&mut self, enabled: bool) -> bool {
        if !enabled && self.trade_data_setting_lock_reason().is_some() {
            return false;
        }
        self.options.set_trade_data_requested(enabled, self.basis)
    }

    fn apply_legend_visibility(&mut self, visibility: LegendVisibility) -> bool {
        let changed = self.options.legend_visibility != visibility;
        self.options.legend_visibility = visibility;
        changed
    }

    fn apply_shared_settings(&mut self, settings: PreparedSettings) {
        self.settings_reconfigure_pending = false;
        let previous_requirements = self.data_requirements();
        let studies = self.apply_chart_style_and_indicators(settings);
        self.studies.restore_snapshot(studies, self.basis);
        self.reconcile_data_requirements(previous_requirements);
    }

    fn apply_visual_options(
        &mut self,
        primary_scale_inverted: bool,
        primary_series_style: Option<persisted::PrimarySeriesStyle>,
        options: ChartOptions,
    ) {
        self.viewport.primary_scale_inverted = primary_scale_inverted;
        if let Some(style) = primary_series_style {
            let ticker = self.data.base_ticker();
            let _ = self.data.set_series_color(ticker, style.color);
            let _ = self.data.set_series_line_width(ticker, style.line_width);
            let _ = self
                .data
                .set_series_stroke_style(ticker, style.stroke_style);
        }
        if self.options.trade_history != options.trade_history {
            self.manual_history = ManualHistory::Idle;
        }
        self.options = options;
    }

    fn apply_chart_style_and_indicators(&mut self, settings: PreparedSettings) -> StudySnapshot {
        let removed_panels = self
            .indicators
            .composition
            .panels
            .iter()
            .map(|panel| panel.id)
            .filter(|panel_id| settings.composition.panel(*panel_id).is_none())
            .collect();
        self.prune_drawings_for_removed_panels(removed_panels);

        self.indicators.instances = settings.instances;
        self.indicators.composition = settings.composition;
        self.prune_stale_indicator_y_ranges();

        self.apply_visual_options(
            settings.primary_scale_inverted,
            settings.primary_series_style,
            settings.options,
        );
        settings.studies
    }

    fn apply_persisted_config(&mut self, config: &persisted::Config) {
        let Ok(settings) = PreparedSettings::from_snapshot(&config.settings) else {
            log::error!("Ignoring saved chart with an invalid panel composition");
            return;
        };

        self.selected_preset = config.selected_preset;
        self.drawings.clear_history();
        self.apply_shared_settings(settings);

        self.drawing_sidebar_visible = config.drawing_sidebar_visible;
        self.drawings.floating_toolbar =
            toolbar::FloatingToolbarState::from_position(config.floating_toolbar_position);
        self.panel_drawings = config.panel_drawings.clone();
        let local = self
            .panel_drawings
            .remove(&self.base_ticker_info().ticker)
            .unwrap_or_else(|| config.drawings.clone());
        self.drawings.tools = DrawingTools::from_drawings(local);
        self.drawings.tools.set_basis(self.basis);

        for series_config in &config.series {
            if config.settings.primary_series_style.is_some()
                && series_config.ticker == self.data.base_ticker().ticker
            {
                continue;
            }
            let Some(index) = self
                .data
                .series()
                .iter()
                .position(|series| series.ticker_info.ticker == series_config.ticker)
            else {
                continue;
            };

            let series_color = series_config
                .accent
                .map(|accent| SeriesColor::theme(Some(accent), series_config.shade))
                .or_else(|| series_config.color.map(SeriesColor::Custom))
                .unwrap_or_else(|| SeriesColor::theme(None, series_config.shade));
            let Some(ticker_info) = self
                .data
                .series()
                .get(index)
                .map(|series| series.ticker_info)
            else {
                continue;
            };

            let _ = self.data.set_series_color(ticker_info, series_color);
            let _ = self
                .data
                .set_series_line_width(ticker_info, series_config.line_width);
            let _ = self
                .data
                .set_series_stroke_style(ticker_info, series_config.stroke_style);
        }
    }

    pub fn apply_settings_snapshot(
        &mut self,
        snapshot: &SettingsSnapshot,
        selected_preset: Option<uuid::Uuid>,
        ticker_store: &data::TickerStore,
    ) -> Option<Vec<FetchDemand>> {
        let current = self.preset_settings();
        if current == *snapshot {
            self.selected_preset = selected_preset;
            return None;
        }
        let mut prepared = PreparedSettings::from_snapshot(snapshot).ok()?;
        prepared.options = prepared.options.with_trade_preferences(self.options);
        self.selected_preset = selected_preset;
        prepared
            .composition
            .copy_comparison_layers_from(&self.indicators.composition);
        prepared.studies.edits = self.studies.snapshot().edits;

        let indicators_or_panels_changed = current.indicator_instances
            != snapshot.indicator_instances
            || current.panels != snapshot.panels;
        let studies_changed = current.active_studies != snapshot.active_studies
            || current.study_configs != snapshot.study_configs;
        let visual_or_splits_changed = current.splits != snapshot.splits
            || current.primary_scale_inverted != snapshot.primary_scale_inverted
            || current.primary_series_style != snapshot.primary_series_style
            || current.options != snapshot.options;

        if indicators_or_panels_changed {
            if studies_changed {
                self.apply_shared_settings(prepared);
            } else {
                let requirements = self.data_requirements();
                self.apply_chart_style_and_indicators(prepared);
                self.reconcile_data_requirements(requirements);
            }
            self.refresh(ticker_store, Refresh::Configure);
            self.reconcile_settings_target(ticker_store);
            self.request_fetch_action(ticker_store)
        } else {
            if visual_or_splits_changed {
                self.indicators.composition.splits = prepared.composition.splits;
                self.apply_visual_options(
                    prepared.primary_scale_inverted,
                    prepared.primary_series_style,
                    prepared.options,
                );
                self.render_invalidation.invalidate();
            }
            let demands = if studies_changed {
                self.sync_studies(&prepared.studies.settings, ticker_store)
            } else {
                None
            };
            self.reconcile_settings_target(ticker_store);
            demands
        }
    }

    fn prune_drawings_for_removed_panels(&mut self, removed_panels: Vec<PanelId>) {
        if removed_panels.is_empty() {
            return;
        }

        for panel_id in removed_panels {
            self.drawings.tools.prune_panel_drawings(panel_id);
            self.panel_drawings.retain(|_, drawings| {
                drawings.retain(|drawing| !drawing.belongs_to_panel(panel_id));
                !drawings.is_empty()
            });
        }

        self.drawings.clear_history();
    }

    fn apply_prepared_settings(
        &mut self,
        settings: PreparedSettings,
        ticker_store: &data::TickerStore,
    ) -> Option<Vec<FetchDemand>> {
        self.apply_shared_settings(settings);
        self.refresh(ticker_store, Refresh::Restore);
        self.reconcile_settings_target(ticker_store);

        self.request_fetch_action(ticker_store)
    }

    pub fn trade_data_enabled(&self) -> bool {
        self.data_requirements().trades
    }

    fn trade_data_setting_lock_reason(&self) -> Option<&'static str> {
        if matches!(self.basis, Basis::Tick(_)) {
            return Some("Trade data is required for tick-based charts");
        }

        self.consumer_data_requirements()
            .trades
            .then_some("Trade data is required by an active indicator or study")
    }

    fn consumer_data_requirements(&self) -> DataRequirements {
        let mut requirements = self
            .indicators
            .data_requirements(self.basis, self.data.base_ticker());
        requirements.trades |=
            matches!(self.basis, Basis::Tick(_)) || self.studies.requires_trade_data();
        requirements
    }

    fn data_requirements(&self) -> DataRequirements {
        let mut requirements = self.consumer_data_requirements();
        requirements.trades |= self.options.trade_data_requested || self.options.footprint.visible;
        requirements
    }

    pub fn preset_settings(&self) -> SettingsSnapshot {
        self.settings_snapshot().preset_settings()
    }

    pub fn preset_modified(&self, settings: &SettingsSnapshot) -> bool {
        let Ok(applied) = PreparedSettings::from_snapshot(settings) else {
            return true;
        };
        let mut applied = applied.into_snapshot().preset_settings();
        applied.primary_series_style = applied
            .primary_series_style
            .or_else(|| self.primary_series_style());
        self.preset_settings() != applied
    }

    fn prepare_preset_settings(
        &self,
        settings: &SettingsSnapshot,
    ) -> Result<PreparedSettings, String> {
        let missing = settings
            .indicator_instances
            .iter()
            .filter(|instance| !instance.kind.is_registered())
            .map(|instance| instance.kind.to_string())
            .collect::<std::collections::BTreeSet<_>>();
        if !missing.is_empty() {
            return Err(format!(
                "Install these indicators before applying: {}",
                missing.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }

        let prepared = PreparedSettings::from_snapshot(&settings.clone().normalized_preset())
            .map_err(|_| "This preset must have exactly one price panel.".to_string())?;
        let active = prepared.composition.selected_indicators();
        if prepared.instances.instances().len() != settings.indicator_instances.len() {
            return Err(
                "This preset contains invalid or duplicate indicator configurations.".into(),
            );
        }
        for instance in prepared.instances.instances() {
            for input in instance.source_bindings.keys() {
                prepared
                    .instances
                    .validate_source_binding(&active, instance.id, input)
                    .map_err(|error| format!("{}: {error}", instance.kind))?;
            }
        }

        Ok(prepared)
    }

    pub fn apply_preset(
        &mut self,
        id: uuid::Uuid,
        settings: &SettingsSnapshot,
        ticker_store: &data::TickerStore,
    ) -> Result<ChartUpdate, String> {
        let mut prepared = self.prepare_preset_settings(settings)?;
        prepared.options = prepared.options.with_trade_preferences(self.options);
        prepared
            .composition
            .copy_comparison_layers_from(&self.indicators.composition);
        prepared.studies.edits = self.studies.snapshot().edits;
        self.selected_preset = Some(id);
        Ok(ChartUpdate {
            demands: self
                .apply_prepared_settings(prepared, ticker_store)
                .unwrap_or_default(),
            settings_changed: true,
            ..ChartUpdate::default()
        })
    }

    fn primary_series_style(&self) -> Option<persisted::PrimarySeriesStyle> {
        self.data
            .base_series()
            .map(|series| persisted::PrimarySeriesStyle {
                color: series.color(),
                line_width: series.line_width(),
                stroke_style: series.stroke_style(),
            })
    }

    pub fn settings_snapshot(&self) -> SettingsSnapshot {
        let studies = self.studies.snapshot();
        SettingsSnapshot {
            primary_scale_inverted: self.viewport.primary_scale_inverted,
            primary_series_style: self.primary_series_style(),
            options: self.options,
            panels: self
                .indicators
                .composition
                .panels
                .iter()
                .map(persisted::panel_config_from_spec)
                .collect(),
            splits: self.indicators.composition.splits.clone(),
            active_studies: studies.settings.active,
            study_configs: studies.settings.configs,
            tpo_profile_edits: studies.edits,
            indicator_instances: self.indicators.instances.instances().to_vec(),
        }
    }

    pub fn desired_streams(&self) -> Vec<StreamKind> {
        match self.basis {
            Basis::Time(timeframe) => {
                let mut streams = Vec::new();

                if self.data_requirements().trades {
                    streams.push(StreamKind::Trades {
                        ticker_info: self.data.base_ticker(),
                    });
                }
                streams.extend(self.data.selected_tickers().into_iter().map(|ticker_info| {
                    StreamKind::Kline {
                        ticker_info,
                        timeframe,
                    }
                }));

                streams.extend(self.studies.additional_streams(self.basis, &self.data));
                streams
            }
            Basis::Tick(_) => vec![StreamKind::Trades {
                ticker_info: self.data.base_ticker(),
            }],
        }
    }

    pub fn serializable_config(&self) -> persisted::Config {
        let mut panel_drawings = self.panel_drawings.clone();
        let local: Vec<_> = self.drawings.tools.local_time_drawings().cloned().collect();
        if !local.is_empty() {
            panel_drawings.insert(self.base_ticker_info().ticker, local);
        }
        persisted::Config {
            selected_preset: self.selected_preset,
            settings: self.settings_snapshot(),
            drawings: Vec::new(),
            panel_drawings,
            floating_toolbar_position: self.drawings.floating_toolbar.position,
            drawing_sidebar_visible: self.drawing_sidebar_visible,
            series: self
                .data
                .series()
                .iter()
                .filter(|series| series.ticker_info != self.data.base_ticker())
                .map(|series| {
                    let color = series.color();
                    persisted::SeriesConfig {
                        ticker: series.ticker_info.ticker,
                        color: match color {
                            SeriesColor::Custom(color) => Some(color),
                            SeriesColor::Theme(_) => None,
                        },
                        accent: color.accent_value(),
                        shade: color
                            .theme_color()
                            .map_or(data::config::theme::ThemeColorShade::Base, |color| {
                                color.shade
                            }),
                        line_width: series.line_width(),
                        stroke_style: series.stroke_style(),
                    }
                })
                .collect(),
        }
    }
}

impl From<KlineWidgetEvent> for Message {
    fn from(event: KlineWidgetEvent) -> Self {
        Self::Chart(event)
    }
}

struct RenderInvalidation {
    revision: u64,
    last_data_redraw_at: Instant,
    data_redraw_pending: bool,
}

impl RenderInvalidation {
    fn new() -> Self {
        Self {
            revision: 0,
            last_data_redraw_at: Instant::now(),
            data_redraw_pending: false,
        }
    }

    fn revision(&self) -> u64 {
        self.revision
    }

    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    fn request_data_redraw(&mut self) {
        self.data_redraw_pending = true;
    }

    fn data_redraw_due(&self, now: Instant) -> bool {
        self.data_redraw_pending
            && now.saturating_duration_since(self.last_data_redraw_at)
                >= MIN_FULL_CACHE_REFRESH_INTERVAL
    }

    fn invalidate_data(&mut self) {
        self.last_data_redraw_at = Instant::now();
        self.data_redraw_pending = false;
        self.invalidate();
    }
}

pub enum ChartCommand {
    SetBasis(Basis),
    JumpToDate(UnixMs),
    SetTradeDataEnabled(bool),
    SetLegendVisibility(LegendVisibility),

    SetCandlestickConfig {
        config: CandlestickConfig,
    },
    ResetCandlestickSettings,
    SetCandlestickMark {
        mark: MarkKind,
    },
    SetCandlestickVisible {
        visible: bool,
    },

    SetFootprintVisible {
        visible: bool,
    },
    SetFootprintClusterKind {
        kind: ClusterKind,
    },
    SetFootprintClusterScaling {
        scaling: ClusterScaling,
    },
    SetFootprintImbalanceConfig {
        config: FootprintImbalanceConfig,
    },
    SetFootprintPocConfig {
        config: FootprintPocConfig,
    },
    ResetFootprintSettings,
    SetTickMultiplier {
        multiplier: TickMultiplier,
    },

    AddIndicator(IndicatorId),
    AddIndicatorOnSource {
        kind: IndicatorId,
        input_id: String,
        source: IndicatorOutputRef,
    },
    RemoveIndicator(IndicatorInstanceId),
    Indicator(IndicatorCommand),
    Study(StudyCommand),
    StudyInteraction(StudyObjectEvent),

    ToggleComparisonVisibility {
        ticker_info: TickerInfo,
    },
    SetSeriesColor {
        ticker_info: TickerInfo,
        color: SeriesColor,
    },
    SetSeriesLineWidth {
        ticker_info: TickerInfo,
        width: u8,
    },
    SetSeriesStrokeStyle {
        ticker_info: TickerInfo,
        stroke_style: LineStrokeStyle,
    },
    ResetSeriesSettings {
        ticker_info: TickerInfo,
    },
    AddTicker {
        ticker_info: TickerInfo,
    },
    RemoveTicker {
        ticker_info: TickerInfo,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdatePolicy {
    Redraw,
    DeferredReconfigure,
    ImmediateReconfigure,
}

impl StudyChange {
    fn policy(self) -> Option<UpdatePolicy> {
        match self {
            Self::Unchanged => None,
            Self::Visual => Some(UpdatePolicy::Redraw),
            Self::Reconfigure => Some(UpdatePolicy::DeferredReconfigure),
            Self::Membership => Some(UpdatePolicy::ImmediateReconfigure),
        }
    }
}

impl ChartCommand {
    fn indicator_input(command: IndicatorInputCommand) -> Self {
        Self::Indicator(IndicatorCommand::InputChanged(command))
    }

    fn indicator_style(command: IndicatorStyleCommand) -> Self {
        Self::Indicator(IndicatorCommand::StyleChanged(command))
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;
    fn ticker() -> TickerInfo {
        TickerInfo::new(
            exchange::Ticker::new("BTCUSDT", exchange::adapter::Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }
    fn time(n: u64) -> UnixMs {
        UnixMs::new(n * 60_000)
    }
    fn bar(n: u64) -> exchange::Kline {
        let price = 100. + (n % 100) as f64;
        exchange::Kline::new(
            time(n),
            price,
            price + 1.,
            price - 1.,
            price,
            exchange::Volume::TotalOnly(exchange::unit::Qty::from_f64(1.)),
            ticker().min_ticksize,
        )
    }

    #[test]
    fn distant_jumps_and_timeframe_changes_keep_the_destination() {
        let mut store = data::TickerStore::default();
        let current = UnixMs::now().floor_to(Timeframe::M1).as_u64() / 60_000;
        let target = (current - 2 * 365 * 1440) / 60 * 60;
        let m1 = Basis::Time(Timeframe::M1);
        store.upsert_live_kline(ticker(), Timeframe::M1, bar(current));
        let mut chart = KlineChart::new(m1, &[ticker()], &store);
        chart.viewport.plot_width = Some(900.);
        let (from, to) = chart.jump_window(Timeframe::M1, time(target));
        assert!(from <= time(target) && to > time(target));
        assert!(to.saturating_diff(from) <= chart.visible_points() * 3 * 60_000);
        chart.queue_jump(&store, Timeframe::M1, time(target - 100));
        chart.queue_jump(&store, Timeframe::M1, time(target));
        assert!(matches!(chart.jump_state,JumpState::Queued(d) if d.from==time(target)));
        store.insert_kline_page(ticker(), Timeframe::M1, (from, to), &[bar(target)]);
        chart.queue_jump(&store, Timeframe::M1, time(target));
        assert_eq!(chart.visible_center_time(), Some(time(target)));
        assert_eq!(chart.data.history_target(), Some(time(target)));
        chart.apply_command(ChartCommand::SetBasis(Basis::Time(Timeframe::H1)), &store);
        assert_eq!(chart.basis, m1);
        assert!(matches!(chart.jump_state,JumpState::Queued(d) if d.from==time(target)));
        store.insert_kline_page(
            ticker(),
            Timeframe::H1,
            (time(target), time(target + 60)),
            &[bar(target)],
        );
        chart.queue_jump(&store, Timeframe::H1, time(target));
        assert_eq!(chart.visible_center_time(), Some(time(target)));
        store.upsert_live_kline(ticker(), Timeframe::H1, bar(current / 60 * 60));
        chart.refresh(&store, Refresh::Market);
        assert_eq!(chart.visible_center_time(), Some(time(target)));
        chart.apply_command(ChartCommand::SetBasis(m1), &store);
        assert_eq!(chart.visible_center_time(), Some(time(target)));
        chart.queue_jump(&store, Timeframe::M1, time(current));
        assert_eq!(chart.data.history_target(), None);
        assert_eq!(
            chart.data.base_series().unwrap().first_time(),
            Some(time(current))
        );
    }

    #[test]
    fn failed_and_superseded_requests_never_move_the_chart() {
        let handles =
            exchange::adapter::AdapterHandles::spawn_venues(&reqwest::Client::new(), [], None);
        let mut fetcher = FetchCoordinator::new(handles, None);
        let mut tasks = Vec::new();
        let mut store = data::TickerStore::default();
        let basis = Basis::Time(Timeframe::M1);
        store.upsert_live_kline(ticker(), Timeframe::M1, bar(50000));
        let mut chart = KlineChart::new(basis, &[ticker()], &store);
        chart.viewport.plot_width = Some(700.);
        chart.queue_jump(&store, Timeframe::H1, time(1200));
        let JumpState::Queued(demand) = chart.jump_state else {
            panic!("expected uncached destination");
        };
        fetcher.defer_ranges(demand.key, vec![(demand.from, demand.to)]);
        chart.maintain_jump(&store, &mut fetcher, &mut tasks);
        assert!(matches!(chart.jump_state, JumpState::Failed(_)));
        assert_eq!(chart.basis, basis);
        chart.queue_jump(&store, Timeframe::M1, time(100));
        chart.maintain_jump(&store, &mut fetcher, &mut tasks);
        assert!(matches!(chart.jump_state, JumpState::Pending(_)));
        chart.return_to_live(&store);
        store.insert_kline_page(ticker(), Timeframe::M1, (time(100), time(101)), &[bar(100)]);
        chart.maintain_jump(&store, &mut fetcher, &mut tasks);
        chart.refresh(&store, Refresh::Market);
        assert_eq!(
            chart.data.base_series().unwrap().first_time(),
            Some(time(50000))
        );
        assert_eq!(chart.data.history_target(), None);
    }

    #[test]
    fn navigation_releases_automatic_trade_request_only() {
        let mut store = data::TickerStore::default();
        store.insert_kline_page(ticker(), Timeframe::M1, (time(100), time(101)), &[bar(100)]);
        store.upsert_live_kline(ticker(), Timeframe::M1, bar(50_000));
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M1), &[ticker()], &store);

        chart.options.trade_history = TradeHistoryMode::Automatic;
        let initial = chart.trade_request;
        chart.show_destination(&store, Timeframe::M1, time(100));
        let after_jump = chart.trade_request;
        assert_ne!(after_jump, initial);
        chart.return_to_live(&store);
        let after_live = chart.trade_request;
        assert_ne!(after_live, after_jump);

        chart.options.trade_history = TradeHistoryMode::Manual;
        let manual = chart.trade_request;
        chart.show_destination(&store, Timeframe::M1, time(100));
        assert_eq!(chart.trade_request, manual);
        chart.return_to_live(&store);
        assert_eq!(chart.trade_request, manual);
    }
}
