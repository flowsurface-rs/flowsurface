mod drawing;
mod history;
mod indicator_browser;
mod layout;
mod presentation;
mod profile;
mod rebuild;
mod settings;
mod studies;
mod toolbar;
mod updates;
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

use drawing::{DrawingMessage, DrawingState, DrawingTools, DrawingUpdate};
use layout::{IndicatorRebuildReason, IndicatorState};
use settings::{InspectorEffect, InspectorState, SettingsContext};
use studies::{StudyChange, StudyCommand, StudySnapshot, StudyState};
use updates::DataUpdateEffect;
use viewport::ViewportState;

pub use layout::{IndicatorCommand, IndicatorInputCommand, IndicatorStyleCommand};
pub use settings::Message as SettingsMessage;
pub use updates::DataUpdate;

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
use exchange::{TickMultiplier, TickerInfo, UnixMs};

use std::time::Instant;

const DEFAULT_HORIZONTAL_OFFSET_UNITS: f32 = 8.0;
const DEFAULT_TICK_MULTIPLIER: TickMultiplier = TickMultiplier(25);
const FLOATING_TOOLBAR_MARGIN: f32 = 8.0;
const FLOATING_TOOLBAR_HANDLE_WIDTH: f32 = 28.0;
const FLOATING_TOOLBAR_HEIGHT: f32 = 36.0;
const SETTINGS_SIDEBAR_WIDTH: f32 = 240.0;

pub enum Action {
    RemoveSeries(TickerInfo),
    RequestFetch(Vec<FetchDemand>),
    OpenUrl(String),
    OpenNetworkSettings,
    FocusWidget(iced::widget::Id),
    SharedChartResources(Box<ChartResourcesMessage>),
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
    OpenNetworkSettings,
}

pub struct KlineChart {
    pub selected_preset: Option<uuid::Uuid>,
    basis: Basis,
    viewport: ViewportState,
    options: ChartOptions,
    data: KlineData,
    applied_oi_rev: u64,
    indicators: IndicatorState,
    drawings: DrawingState,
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
    fn from_snapshot(snapshot: &SettingsSnapshot, basis: Basis) -> Result<Self, String> {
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
            studies: StudySnapshot::from_settings(snapshot).normalized_for_basis(basis),
            composition,
            instances,
        })
    }

    fn settings_snapshot(&self) -> SettingsSnapshot {
        SettingsSnapshot {
            primary_scale_inverted: self.primary_scale_inverted,
            primary_series_style: self.primary_series_style,
            options: self.options,
            panels: self
                .composition
                .panels
                .iter()
                .map(persisted::panel_config_from_spec)
                .collect(),
            splits: self.composition.splits.clone(),
            active_studies: self.studies.active.clone(),
            study_configs: self.studies.configs.clone(),
            tpo_profile_edits: self.studies.edits.clone(),
            indicator_instances: self.instances.instances().to_vec(),
        }
    }
}

impl KlineChart {
    pub fn new(basis: Basis, tickers: &[TickerInfo], ticker_store: &data::TickerStore) -> Self {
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
            data: KlineData::new(base_ticker, tick_multiplier),
            applied_oi_rev: 0,
            indicators,
            drawings: DrawingState::default(),
            studies: StudyState::default(),
            inspector: InspectorState::default(),
            indicator_browser: indicator_browser::State::default(),
            drawing_sidebar_visible: true,
            last_maintenance_at: Instant::now(),
            render_invalidation: RenderInvalidation::new(),
            settings_reconfigure_pending: false,
        };

        let _ = chart.data.add_ticker(base_ticker, chart.basis);
        for ticker in tickers.iter().copied() {
            if ticker != base_ticker {
                let _ = chart.data.add_ticker(ticker, chart.basis);
            }
        }

        let selected_tickers = chart.data.selected_tickers();
        chart
            .data
            .configure_series_for_basis(chart.basis, ticker_store);
        chart.drawings.tools.set_basis(basis);
        chart.sync_tick_drawing_sequence();
        chart
            .indicators
            .composition
            .sync_comparison_sources(chart.data.base_ticker(), &selected_tickers);
        chart.sync_from_store(ticker_store);
        chart.refresh_indicator_presentation(ticker_store);
        chart
    }

    pub fn new_with_config(
        basis: Basis,
        tickers: &[TickerInfo],
        config: &persisted::Config,
        ticker_store: &data::TickerStore,
    ) -> Self {
        let mut chart = Self::new(basis, tickers, ticker_store);
        chart.apply_persisted_config(config, ticker_store);
        chart.viewport.reset_autoscale();
        chart.sync_from_store(ticker_store);
        chart
    }

    pub fn update(
        &mut self,
        message: Message,
        chart_settings: &mut ChartSettings,
        ticker_store: &data::TickerStore,
    ) -> Option<Action> {
        match message {
            Message::IndicatorRebuildCompleted { job_id } => {
                self.complete_indicator_rebuild(job_id, ticker_store);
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
                    return Some(Action::SharedChartResources(Box::new(
                        ChartResourcesMessage::IndicatorCatalog(manifest::Message::Open),
                    )));
                }
                indicator_browser::Message::Back => {
                    self.indicator_browser.go_back();
                    return Some(Action::FocusWidget(self.indicator_browser.search_box_id()));
                }
                indicator_browser::Message::CatalogSearchChanged(query) => {
                    self.indicator_browser.set_catalog_query(query);
                }
                indicator_browser::Message::ToggleCatalogEntry(id) => {
                    self.indicator_browser.toggle_catalog_entry(id);
                }
                indicator_browser::Message::Catalog(message) => {
                    return Some(Action::SharedChartResources(Box::new(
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
            Message::OpenNetworkSettings => return Some(Action::OpenNetworkSettings),
            Message::Settings(message) => {
                let effect = self
                    .with_settings_context(|inspector, context| inspector.update(message, context));
                let action = self.apply_inspector_effect(effect, ticker_store);
                self.reconcile_settings_target(ticker_store);
                return action;
            }
            Message::SeriesEditor(message) => {
                let effect = self.with_settings_context(|inspector, context| {
                    inspector.update(SettingsMessage::SeriesEditor(message), context)
                });
                let action = self.apply_inspector_effect(effect, ticker_store);
                self.reconcile_settings_target(ticker_store);
                return action;
            }
            Message::Drawing(message) => {
                let update = self.drawings.update(message, &mut chart_settings.drawing);
                self.apply_drawing_update(update);
            }
            Message::Chart(event) => {
                match event {
                    KlineWidgetEvent::Drawing(event) => {
                        let update = self
                            .drawings
                            .handle_widget_drawing_event(event, &chart_settings.drawing);
                        self.apply_drawing_update(update);
                    }
                    KlineWidgetEvent::Study(event) => {
                        let _ =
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
                        let _ = self.apply_command(
                            ChartCommand::Study(StudyCommand::ToggleVisibility(id)),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::StudyRemove(id) => {
                        let _ = self.apply_command(
                            ChartCommand::Study(StudyCommand::Remove(id)),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::StudiesVisibilityToggled => {
                        let _ = self.apply_command(
                            ChartCommand::Study(StudyCommand::ToggleAllVisibility),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::StudiesExpansionToggled => {
                        let _ = self.apply_command(
                            ChartCommand::Study(StudyCommand::ToggleExpansion),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::StudiesRemove => {
                        let _ = self.apply_command(
                            ChartCommand::Study(StudyCommand::RemoveAll),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::UndoRequested => return self.undo_edit(),
                    KlineWidgetEvent::RedoRequested => return self.redo_edit(),
                    KlineWidgetEvent::EscapePressed => {
                        let _ = self.handle_escape();
                    }
                    KlineWidgetEvent::PrimaryScaleInversionRequested => {
                        self.drawings.finish_pending_edit();
                        self.viewport.primary_scale_inverted =
                            !self.viewport.primary_scale_inverted;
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
                            self.drawings.finish_pending_edit();
                            if self.indicators.composition.set_split(
                                index,
                                split,
                                DEFAULT_MIN_PANEL_RATIO,
                            ) {
                                self.drawings.clear_history();
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::MoveUp { index } => {
                            self.drawings.finish_pending_edit();
                            if index > 0 && self.indicators.composition.move_panel(index, index - 1)
                            {
                                self.refresh_indicator_presentation(ticker_store);
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::MoveDown { index } => {
                            self.drawings.finish_pending_edit();
                            let target = index.saturating_add(1);
                            if target < self.indicators.composition.panels.len()
                                && self.indicators.composition.move_panel(index, target)
                            {
                                self.refresh_indicator_presentation(ticker_store);
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::Close { index } => {
                            self.close_panel_at_index(index);
                        }
                    },
                    KlineWidgetEvent::HorizontalWorldChanged(world) => {
                        self.viewport.horizontal_world = world;
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::HorizontalOffsetChanged(offset) => {
                        self.viewport.horizontal_world =
                            self.viewport.horizontal_world.with_offset(offset);
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::PlotWidthChanged(plot_width) => {
                        if self.viewport.plot_width == Some(plot_width) {
                            return None;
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
                        self.indicators.composition.primary_panel_id()?;
                        if self
                            .viewport
                            .toggle_primary_autoscale(&self.indicators.composition)
                        {
                            self.render_invalidation.invalidate();
                        }
                    }
                    KlineWidgetEvent::PrimaryScaleModeCycleRequested => {
                        self.drawings.finish_pending_edit();
                        let primary_panel_id = self.indicators.composition.primary_panel_id()?;
                        let panel = self.indicators.composition.panel(primary_panel_id)?;

                        if panel.uses_multi_source() {
                            // Multi-source primary scale is forced to percent.
                            return None;
                        }

                        let next_scale = match panel.preferred_scale {
                            PanelScaleMode::Absolute => PanelScaleMode::Logarithmic,
                            PanelScaleMode::Logarithmic => PanelScaleMode::PercentFromBase,
                            PanelScaleMode::PercentFromBase => PanelScaleMode::Absolute,
                            PanelScaleMode::FitVisible | PanelScaleMode::FitVisibleIncludeZero => {
                                PanelScaleMode::Absolute
                            }
                        };

                        if self
                            .indicators
                            .composition
                            .set_panel_preferred_scale(primary_panel_id, next_scale)
                        {
                            self.viewport.primary.reset();

                            self.refresh_indicator_presentation(ticker_store);
                            self.render_invalidation.invalidate();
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
                        let _ = self.apply_command(command, ticker_store);
                    }
                    KlineWidgetEvent::FootprintsVisibilityToggled => {
                        let _ = self.apply_command(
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
                        let _ = self.apply_command(
                            ChartCommand::indicator_style(IndicatorStyleCommand::ToggleVisibility(
                                id,
                            )),
                            ticker_store,
                        );
                    }
                    KlineWidgetEvent::IndicatorRemove(id) => {
                        let _ = self.apply_command(ChartCommand::RemoveIndicator(id), ticker_store);
                    }
                    KlineWidgetEvent::TickerRemove(ticker) if ticker != self.data.base_ticker() => {
                        return Some(Action::RemoveSeries(ticker));
                    }
                    KlineWidgetEvent::TickerRemove(_ticker) => {}
                    KlineWidgetEvent::XAxisDoubleClick => {
                        let world = HorizontalWorld::new(
                            DEFAULT_HORIZONTAL_SPACING_PX,
                            DEFAULT_HORIZONTAL_OFFSET_UNITS,
                        );
                        self.viewport.horizontal_world = world;
                        self.render_invalidation.invalidate();
                    }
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
        self.prepare_visible_trade_profile(ticker_store);
        None
    }

    pub fn view<'a>(
        &'a self,
        timezone: data::UserTimezone,
        pixel_ratio: PixelRatio,
        theme: &'a ThemeState,
        inspector_open: bool,
        ticker_store: &'a data::TickerStore,
        fetch_coordinator: &'a FetchCoordinator,
    ) -> iced::Element<'a, Message> {
        let theme_accents = theme.accents();
        let chart: iced::Element<'_, Message> = if self
            .data
            .series()
            .iter()
            .all(|series| series.is_empty(ticker_store))
        {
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
            let publishing = self.data.publishing_state(ticker_store, trade_data_enabled);
            let drawing_snapshot = self.drawings.tools.snapshot();
            let chart = KlineWidget::new(
                self.data.series(),
                ticker_store,
                self.data.indicator_host(),
                self.basis,
                &self.indicators.composition,
                &self.indicators.instances,
                indicator_presentation,
                theme,
            )
            .with_drawing_snapshot(drawing_snapshot)
            .with_candlestick_config(self.options.candlestick)
            .with_footprint_config(self.options.footprint)
            .with_trade_data_enabled(trade_data_enabled)
            .with_candle_inputs_current(publishing.candles_current)
            .with_trade_inputs_current(publishing.trades_current);
            let chart = self
                .studies
                .configure_widget(
                    chart,
                    self.basis,
                    &self.data,
                    trade_data_enabled && publishing.trades_current,
                    ticker_store,
                )
                .with_legend_visibility(self.options.legend_visibility);

            let chart: iced::Element<'_, Message> = chart
                .with_coordinate_state(self.viewport.horizontal_world, pixel_ratio)
                .with_primary_viewport(self.viewport.primary)
                .with_primary_scale_inverted(self.viewport.primary_scale_inverted)
                .with_known_plot_width(self.viewport.plot_width)
                .with_autoscale_plot_width_offset(self.autoscale_plot_width_offset())
                .with_indicator_ranges(self.viewport.indicator_y_ranges.as_slice())
                .with_timezone(timezone)
                .with_version(
                    self.render_invalidation
                        .revision()
                        .wrapping_add(self.studies.runtime_revision()),
                )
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

    pub fn sync_from_store(&mut self, ticker_store: &data::TickerStore) {
        let previous_latest = if self.basis.is_time() {
            self.data
                .base_series()
                .and_then(|series| series.applied_latest_time())
        } else {
            None
        };
        let updates = self.data.sync_from_store(ticker_store);
        let trade_changes = if self.trade_data_enabled() {
            self.data.sync_time_trades(ticker_store)
        } else {
            Vec::new()
        };
        let oi_rev = match self.basis {
            Basis::Time(timeframe) => ticker_store.oi_rev(self.data.base_ticker(), timeframe),
            Basis::Tick(_) => 0,
        };
        let oi_changed = self.applied_oi_rev != oi_rev;
        self.applied_oi_rev = oi_rev;

        let studies_changed =
            self.studies
                .sync_kline_profiles(self.basis, &self.data, ticker_store);
        let study_live_changed = self.basis.is_time()
            && self
                .studies
                .profile_kline_timeframe(self.basis, &self.data)
                .and_then(|timeframe| {
                    let latest = ticker_store
                        .kline_time_index(self.data.base_ticker(), timeframe)
                        .last()
                        .copied()?;
                    Some(self.studies.apply_live_kline(
                        self.basis,
                        &self.data,
                        timeframe,
                        self.data.base_ticker(),
                        latest,
                        ticker_store,
                    ))
                })
                .unwrap_or(false);
        if study_live_changed {
            self.render_invalidation.request_data_redraw();
        }
        if updates.is_empty()
            && trade_changes.is_empty()
            && !oi_changed
            && !studies_changed
            && !study_live_changed
        {
            return;
        }
        if oi_changed {
            self.indicators.mark_for_inputs(
                &self.data,
                &[IndicatorInputSource::OpenInterest],
                IndicatorRebuildReason::InputFetch,
            );
        }
        for (ticker, scope) in trade_changes {
            self.indicators.mark_for_trade_ticker(
                &self.data,
                ticker,
                IndicatorRebuildReason::HistoricalDataChanged(scope),
            );
        }
        let base_ticker = self.data.base_ticker();
        for (ticker, update) in updates {
            if ticker == base_ticker {
                updates::remap_indicator_outputs(
                    &mut self.data,
                    &mut self.indicators,
                    update.index_change,
                );
            }
            self.indicators.mark_for_candle_ticker(
                &self.data,
                ticker,
                IndicatorRebuildReason::HistoricalDataChanged(update.scope),
            );
        }
        if self.basis.is_time() {
            let trade_data_enabled = self.trade_data_enabled();
            let indicator_ids = self.indicators.incremental_ids();
            let (committed_bar, mut coverage_frames) = self.data.committed_bar_transition(
                previous_latest,
                self.basis,
                &indicator_ids,
                trade_data_enabled,
                ticker_store,
            );
            if let Some(frame) =
                self.data
                    .latest_indicator_frame(self.basis, trade_data_enabled, ticker_store)
            {
                coverage_frames.push(frame);
            }
            self.indicators.update_coverage_frames(&coverage_frames);
            self.indicators.set_preview_dirty(!committed_bar);
        }
        self.refresh_indicator_presentation(ticker_store);
        self.render_invalidation.invalidate();
    }

    pub fn wants_candle_wakeup(
        &self,
        wakeups: &rustc_hash::FxHashSet<(exchange::TickerInfo, exchange::Timeframe)>,
    ) -> bool {
        let study_timeframe = self.studies.profile_kline_timeframe(self.basis, &self.data);
        let base_ticker = self.data.base_ticker();
        wakeups.iter().any(|&(ticker, timeframe)| {
            (ticker == base_ticker && study_timeframe == Some(timeframe))
                || self.data.series().iter().any(|series| {
                    series.ticker_info == ticker
                        && (series.basis() == Basis::Time(timeframe)
                            || timeframe == exchange::Timeframe::M1)
                })
        })
    }

    pub fn reconcile_candle_wakeup(&mut self, ticker_store: &data::TickerStore) {
        self.sync_from_store(ticker_store);
        self.redraw_data_if_due(Instant::now(), ticker_store);
    }

    pub fn activate_from_store(&mut self, ticker_store: &data::TickerStore) {
        self.sync_from_store(ticker_store);
        if self
            .studies
            .rebuild(self.basis, &self.data, UnixMs::now(), ticker_store)
        {
            self.render_invalidation.invalidate();
        }
    }

    pub fn invalidate(
        &mut self,
        now: Option<Instant>,
        ticker_store: &data::TickerStore,
        fetch_coordinator: Option<&FetchCoordinator>,
    ) -> Option<ChartAction> {
        self.sync_from_store(ticker_store);

        if let Some(ts) = now {
            self.last_maintenance_at = ts;

            if self.flush_settings_update(ticker_store) {
                self.render_invalidation.invalidate();
            }

            if self
                .studies
                .rebuild(self.basis, &self.data, UnixMs::now(), ticker_store)
            {
                self.render_invalidation.invalidate();
            }

            let action = self
                .request_fetch_action(ticker_store)
                .map(ChartAction::RequestFetch);
            if let Some(fetch_coordinator) = fetch_coordinator {
                self.recalculate_indicators(ticker_store, fetch_coordinator);
            }
            self.preview_clean_indicators(ticker_store);
            self.redraw_data_if_due(ts, ticker_store);
            self.prepare_visible_trade_profile(ticker_store);
            return action;
        }

        self.render_invalidation.invalidate();
        self.prepare_visible_trade_profile(ticker_store);
        None
    }

    pub fn rebuild_indicators(
        &mut self,
        ticker_store: &data::TickerStore,
        fetch_coordinator: &FetchCoordinator,
    ) -> Option<iced::Task<Message>> {
        if let Some(job_id) = self.indicators.pending_rebuild_job() {
            self.complete_indicator_rebuild(job_id, ticker_store);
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
            ticker_store,
        )?;
        self.refresh_indicator_presentation(ticker_store);
        self.render_invalidation.invalidate();
        Some(iced::Task::perform(worker, |job_id| {
            Message::IndicatorRebuildCompleted { job_id }
        }))
    }

    fn complete_indicator_rebuild(&mut self, job_id: u64, ticker_store: &data::TickerStore) {
        let trade_data_enabled = self.trade_data_enabled();
        if self.indicators.complete_full_rebuild(
            &mut self.data,
            job_id,
            self.basis,
            trade_data_enabled,
            ticker_store,
        ) {
            self.render_invalidation.invalidate();
        }
        self.refresh_indicator_presentation(ticker_store);
    }

    fn request_settings_update(&mut self, policy: UpdatePolicy, ticker_store: &data::TickerStore) {
        match policy {
            UpdatePolicy::Redraw => self.render_invalidation.invalidate(),
            UpdatePolicy::DeferredReconfigure => self.settings_reconfigure_pending = true,
            UpdatePolicy::ImmediateReconfigure => {
                self.settings_reconfigure_pending = true;
                self.flush_settings_update(ticker_store);
                self.render_invalidation.invalidate();
            }
        }
    }

    fn flush_settings_update(&mut self, ticker_store: &data::TickerStore) -> bool {
        if !std::mem::take(&mut self.settings_reconfigure_pending) {
            return false;
        }

        self.data
            .configure_series_for_basis(self.basis, ticker_store);
        self.sync_from_store(ticker_store);
        self.reconcile_indicator_layout(false, ticker_store);
        self.sync_tick_drawing_sequence();
        self.prune_stale_indicator_y_ranges();
        self.refresh_indicator_presentation(ticker_store);
        true
    }

    pub fn pane_settings_view(&self) -> InspectorContent<'static, Message> {
        super::settings::kline_cfg_view(
            self.trade_data_enabled(),
            self.options.legend_visibility,
            self.trade_data_setting_lock_reason(),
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
        self.has_settings_target()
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
        self.inspector.dismiss_reset_confirmation() || self.close_contextual_settings()
    }

    pub fn left_sidebar_visible(&self) -> bool {
        self.has_settings_target() || self.drawing_sidebar_visible
    }

    fn remove_ticker(&mut self, ticker_info: TickerInfo) -> bool {
        if ticker_info == self.data.base_ticker() || !self.data.remove_ticker(ticker_info) {
            return false;
        }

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

        self.indicators.mark_for_candle_ticker(
            &self.data,
            ticker_info,
            IndicatorRebuildReason::IndicatorStructureChanged,
        );
        true
    }

    fn indicator_presentation_context(&self) -> IndicatorPresentationContext {
        self.indicators.presentation_context()
    }

    fn indicator_history_requirement(
        &self,
        active_indicators: &[IndicatorInstanceId],
        visible_points: u64,
        ticker_store: &data::TickerStore,
    ) -> persisted::IndicatorHistoryRequirement {
        let reference_time = match self.basis {
            Basis::Time(timeframe) => visible_window(
                self.data.series(),
                self.viewport.horizontal_world.offset(),
                timeframe,
                visible_points,
                ticker_store,
            )
            .map(|(start, _)| start)
            .unwrap_or_else(UnixMs::now),
            Basis::Tick(_) => UnixMs::now(),
        };
        self.indicators
            .history_requirement(active_indicators, self.basis, reference_time)
    }

    fn recalculate_indicators(
        &mut self,
        ticker_store: &data::TickerStore,
        fetch_coordinator: &FetchCoordinator,
    ) -> bool {
        let trade_data_enabled = self.trade_data_enabled();
        let changed = self.indicators.recalculate(
            &mut self.data,
            fetch_coordinator,
            self.basis,
            trade_data_enabled,
            ticker_store,
        );
        if changed {
            self.refresh_indicator_presentation(ticker_store);
            self.render_invalidation.invalidate();
        }
        changed
    }

    fn preview_clean_indicators(&mut self, ticker_store: &data::TickerStore) -> bool {
        let trade_data_enabled = self.trade_data_enabled();
        let changed = self.indicators.preview_clean(
            &mut self.data,
            self.basis,
            trade_data_enabled,
            ticker_store,
        );
        if changed {
            self.refresh_indicator_presentation(ticker_store);
            self.render_invalidation.invalidate();
        }
        changed
    }

    fn reconcile_indicator_layout(&mut self, rebuild_all: bool, ticker_store: &data::TickerStore) {
        let selected_tickers = self.data.selected_tickers();
        self.indicators
            .composition
            .sync_comparison_sources(self.data.base_ticker(), &selected_tickers);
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

    fn refresh_indicator_presentation(&mut self, ticker_store: &data::TickerStore) {
        let trade_data_enabled = self.trade_data_enabled();
        self.indicators.refresh_presentation(
            &self.data,
            self.basis,
            trade_data_enabled,
            ticker_store,
        );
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
        let sequence_id = if self.basis.is_time() {
            None
        } else {
            self.data
                .base_series()
                .map(|series| series.trade_sequence_id())
        };
        if self.drawings.tools.sync_tick_sequence(sequence_id) {
            self.drawings.clear_history();
        }
    }

    pub(super) fn redraw_data_if_due(&mut self, now: Instant, ticker_store: &data::TickerStore) {
        let revision = self.render_invalidation.revision();
        self.render_invalidation.flush_data_redraw_if_due(now);
        if self.render_invalidation.revision() != revision {
            self.prepare_visible_trade_profile(ticker_store);
        }
    }

    fn prepare_visible_trade_profile(&mut self, ticker_store: &data::TickerStore) {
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
        let Some(axis) = XAxis::for_series(self.basis, self.data.series(), ticker_store) else {
            return;
        };
        let Some(data_bounds) = axis.data_bounds(self.data.series(), ticker_store) else {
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

    pub fn collect_active_fetch_keys(&self, keys: &mut rustc_hash::FxHashSet<FetchKey>) {
        if let Basis::Time(timeframe) = self.basis {
            for series in self.data.series() {
                keys.insert(FetchKey::Kline {
                    ticker: series.ticker_info,
                    timeframe,
                });
                if timeframe != exchange::Timeframe::M1 {
                    keys.insert(FetchKey::Kline {
                        ticker: series.ticker_info,
                        timeframe: exchange::Timeframe::M1,
                    });
                }
                keys.insert(FetchKey::OpenInterest {
                    ticker: series.ticker_info,
                    timeframe,
                });
            }
        }
        if let Some(profile_tf) = self.studies.profile_kline_timeframe(self.basis, &self.data) {
            keys.insert(FetchKey::Kline {
                ticker: self.data.base_ticker(),
                timeframe: profile_tf,
            });
        }
        for series in self.data.series() {
            keys.insert(FetchKey::Trades {
                ticker: series.ticker_info,
            });
        }
    }

    fn pending_fetch_lines(&self, fetch_coordinator: &FetchCoordinator) -> Vec<String> {
        let mut has_klines = false;
        let mut has_oi = false;
        let mut trade_count: Option<usize> = None;

        if let Basis::Time(timeframe) = self.basis {
            for series in self.data.series() {
                if fetch_coordinator.is_pending(FetchKey::Kline {
                    ticker: series.ticker_info,
                    timeframe,
                }) {
                    has_klines = true;
                }
                if fetch_coordinator.is_pending(FetchKey::OpenInterest {
                    ticker: series.ticker_info,
                    timeframe,
                }) {
                    has_oi = true;
                }
            }
        }
        if let Some(profile_tf) = self.studies.profile_kline_timeframe(self.basis, &self.data)
            && fetch_coordinator.is_pending(FetchKey::Kline {
                ticker: self.data.base_ticker(),
                timeframe: profile_tf,
            })
        {
            has_klines = true;
        }
        for series in self.data.series() {
            if let Some(count) = fetch_coordinator.pending_trade_count(series.ticker_info) {
                trade_count = Some(trade_count.unwrap_or_default().saturating_add(count));
            }
        }

        let mut lines = Vec::with_capacity(3);
        if has_klines {
            lines.push("Fetching Klines...".to_string());
        }
        if let Some(fetched) = trade_count {
            lines.push(format!("Fetching Trades... {fetched} fetched"));
        }
        if has_oi {
            lines.push("Fetching Open Interest...".to_string());
        }
        lines
    }

    pub(in crate::screen::dashboard) fn trade_interest(
        &self,
        store: &data::TickerStore,
    ) -> Option<(data::store::TradeInterest, Option<FetchDemand>)> {
        let ticker = self.data.base_ticker();
        let plan = self.fetch_plan_input(store);
        let range = plan.trade_demand(ticker)?;
        let gap = match plan.desired_trade_fetch_range(ticker, range) {
            Some(FetchRange::Trades(from, to)) => Some(FetchDemand {
                key: FetchKey::Trades { ticker },
                from,
                to,
            }),
            _ => None,
        };
        Some((data::store::TradeInterest { ticker, range }, gap))
    }

    pub(in crate::screen::dashboard) fn trade_recovery_demands(
        &self,
        store: &data::TickerStore,
    ) -> impl Iterator<Item = FetchDemand> {
        let demand = self.trade_interest(store).and_then(|(interest, _)| {
            let (from, end) = store.first_evicted_trade_gap(
                interest.ticker,
                interest.range.0,
                interest.range.1,
            )?;
            Some(FetchDemand {
                key: FetchKey::Trades {
                    ticker: interest.ticker,
                },
                from,
                // Trade demands use an inclusive endpoint.
                to: end.saturating_sub(1),
            })
        });
        demand.into_iter()
    }

    fn fetch_plan_input<'a>(&'a self, store: &'a data::TickerStore) -> FetchPlanInput<'a> {
        let visible_points = self.visible_points();
        let base_ticker = self.data.base_ticker();
        let requirements = self.data_requirements();
        FetchPlanInput {
            basis: self.basis,
            horizontal_offset: self.viewport.horizontal_world.offset(),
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
                store,
            ),
            now: UnixMs::now(),
        }
    }

    fn request_fetch_action(
        &mut self,
        ticker_store: &data::TickerStore,
    ) -> Option<Vec<FetchDemand>> {
        let input = self.fetch_plan_input(ticker_store);
        let horizontal_offset = input.horizontal_offset;
        let visible_points = input.visible_points;
        let batches = input.desired_fetch_batches();

        let window = match self.basis {
            Basis::Time(timeframe) => visible_window(
                self.data.series(),
                horizontal_offset,
                timeframe,
                visible_points,
                ticker_store,
            ),
            Basis::Tick(_) => None,
        };
        let study_ranges =
            self.studies
                .fetch_ranges(self.basis, &self.data, window, UnixMs::now(), ticker_store);

        let mut demands = Vec::new();
        for (range, tickers) in batches
            .into_iter()
            .map(|batch| (batch.range, batch.tickers))
            .chain(study_ranges)
        {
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
                    FetchRange::Trades(from, to) => {
                        demands.push(FetchDemand {
                            key: FetchKey::Trades { ticker },
                            from,
                            to,
                        });
                    }
                }
            }
        }

        if demands.is_empty() {
            return None;
        }
        Some(demands)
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

    fn set_basis(&mut self, basis: Basis, ticker_store: &data::TickerStore) {
        self.drawings.finish_pending_edit();
        let previous_basis = self.basis;
        let basis_changed = previous_basis != basis;
        if basis_changed {
            self.drawings.clear_history();
        }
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
        let preserve_tick_trades =
            matches!((previous_basis, basis), (Basis::Tick(_), Basis::Tick(_)));
        self.basis = basis;
        self.studies.set_basis(basis);

        self.data
            .reset_for_basis(self.basis, preserve_tick_trades, ticker_store);
        self.sync_from_store(ticker_store);
        self.sync_tick_drawing_sequence();
        self.indicators
            .mark_rebuild_pending(IndicatorRebuildReason::BasisChanged);
        let _ = basis_changed;
    }

    fn undo_edit(&mut self) -> Option<Action> {
        if self.drawings.undo() {
            self.render_invalidation.invalidate();
        }
        None
    }

    fn redo_edit(&mut self) -> Option<Action> {
        if self.drawings.redo() {
            self.render_invalidation.invalidate();
        }
        None
    }

    fn close_panel_at_index(&mut self, index: usize) -> bool {
        self.drawings.finish_pending_edit();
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
        let before_drawings = self.drawings.tools.edit_state();

        let _ = self.drawings.tools.prune_panel_drawings(panel_id);

        let mut indicator_removed = false;
        for id in indicator_ids {
            indicator_removed |= self.indicators.remove_indicator_instance(id);
        }
        let panel_removed = self.indicators.composition.panel(panel_id).is_some()
            && self.indicators.composition.remove_panel(panel_id);
        let changed = indicator_removed || panel_removed;

        if !changed {
            self.drawings.tools.restore_edit_state(before_drawings);
            return false;
        }

        self.reconcile_data_requirements(previous_requirements);
        let _ = self.viewport.indicator_y_ranges.reset(panel_id);
        self.drawings.clear_history();
        self.request_settings_update(
            UpdatePolicy::DeferredReconfigure,
            &data::TickerStore::default(),
        );
        true
    }

    fn apply_browser_action(
        &mut self,
        command: ChartCommand,
        ticker_store: &data::TickerStore,
    ) -> Option<Action> {
        match self.apply_command(command, ticker_store) {
            Some(ChartAction::RequestFetch(fetch)) => Some(Action::RequestFetch(fetch)),
            _ => None,
        }
    }

    fn apply_inspector_effect(
        &mut self,
        effect: InspectorEffect,
        ticker_store: &data::TickerStore,
    ) -> Option<Action> {
        match effect {
            InspectorEffect::None => None,
            InspectorEffect::Command(command) => {
                match self.apply_command_inner(command, ticker_store) {
                    Some(ChartAction::RequestFetch(fetch)) => Some(Action::RequestFetch(fetch)),
                    _ => None,
                }
            }
            InspectorEffect::StudyConfigurator(message) => {
                let command = self.studies.update_configurator(message)?;
                let _ = self.apply_command_inner(ChartCommand::Study(command), ticker_store);
                None
            }
            InspectorEffect::OpenUrl(url) => Some(Action::OpenUrl(url)),
        }
    }

    pub fn apply_data(&mut self, update: DataUpdate<'_>, ticker_store: &data::TickerStore) {
        let trade_data_enabled = self.trade_data_enabled();
        let effect = update.apply(
            self.basis,
            &mut self.data,
            &mut self.indicators,
            trade_data_enabled,
            ticker_store,
        );
        self.sync_tick_drawing_sequence();
        match effect {
            DataUpdateEffect::Unchanged => {}
            DataUpdateEffect::LiveChanged => {
                self.render_invalidation.request_data_redraw();
                self.redraw_data_if_due(Instant::now(), ticker_store);
            }
        }
        self.studies
            .apply_data_update(&update, &effect, self.data.base_ticker());
        if !matches!(effect, DataUpdateEffect::Unchanged) {
            self.refresh_indicator_presentation(ticker_store);
            if !self.render_invalidation.data_redraw_pending {
                self.prepare_visible_trade_profile(ticker_store);
            }
        }
    }

    pub fn apply_command(
        &mut self,
        command: ChartCommand,
        ticker_store: &data::TickerStore,
    ) -> Option<ChartAction> {
        let action = self.apply_command_inner(command, ticker_store);
        self.reconcile_settings_target(ticker_store);
        self.prepare_visible_trade_profile(ticker_store);
        action
    }

    fn apply_command_inner(
        &mut self,
        command: ChartCommand,
        ticker_store: &data::TickerStore,
    ) -> Option<ChartAction> {
        let mut request_fetch = false;
        let previous_requirements = self.data_requirements();
        let previous_panels = self
            .indicators
            .composition
            .panels
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>();

        let policy = match command {
            ChartCommand::SetBasis(basis) => {
                self.set_basis(basis, ticker_store);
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
            ChartCommand::Study(command) => self.apply_study_command(command),
            ChartCommand::StudyInteraction(event) => {
                self.studies
                    .apply_interaction(event, self.basis, &self.data);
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
                if changed {
                    let _ = ticker_info;
                    let selected_tickers = self.data.selected_tickers();
                    self.indicators
                        .composition
                        .sync_comparison_sources(self.data.base_ticker(), &selected_tickers);
                    self.indicators.mark_for_candle_ticker(
                        &self.data,
                        ticker_info,
                        IndicatorRebuildReason::IndicatorStructureChanged,
                    );
                }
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

        if let Some(policy) = policy {
            self.request_settings_update(policy, ticker_store);
            if policy != UpdatePolicy::ImmediateReconfigure {
                self.refresh_indicator_presentation(ticker_store);
            }
            if request_fetch && policy == UpdatePolicy::ImmediateReconfigure {
                return self
                    .request_fetch_action(ticker_store)
                    .map(ChartAction::RequestFetch);
            }
        }
        None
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

    fn apply_study_command(&mut self, command: StudyCommand) -> Option<UpdatePolicy> {
        let previous_ids = self
            .studies
            .active()
            .map(|study| study.id())
            .collect::<Vec<_>>();
        let change = self
            .studies
            .apply(command, self.basis, self.trade_data_enabled());
        let policy = match change {
            StudyChange::Unchanged => return None,
            StudyChange::Visual => UpdatePolicy::Redraw,
            StudyChange::Reconfigure => UpdatePolicy::DeferredReconfigure,
        };
        Some(
            if previous_ids
                .into_iter()
                .eq(self.studies.active().map(|study| study.id()))
            {
                policy
            } else {
                UpdatePolicy::ImmediateReconfigure
            },
        )
    }

    fn apply_shared_settings(
        &mut self,
        settings: PreparedSettings,
        ticker_store: &data::TickerStore,
    ) {
        self.settings_reconfigure_pending = false;
        let previous_requirements = self.data_requirements();
        self.indicators.instances = settings.instances;
        self.indicators.composition = settings.composition;

        self.viewport.primary_scale_inverted = settings.primary_scale_inverted;
        if let Some(style) = settings.primary_series_style {
            let ticker = self.data.base_ticker();
            let _ = self.data.set_series_color(ticker, style.color);
            let _ = self.data.set_series_line_width(ticker, style.line_width);
            let _ = self
                .data
                .set_series_stroke_style(ticker, style.stroke_style);
        }

        self.options = settings.options;
        self.studies.restore_snapshot(settings.studies);

        self.reconcile_indicator_layout(true, ticker_store);
        self.sync_tick_drawing_sequence();
        self.prune_stale_indicator_y_ranges();
        self.reconcile_data_requirements(previous_requirements);
    }

    fn apply_persisted_config(
        &mut self,
        config: &persisted::Config,
        ticker_store: &data::TickerStore,
    ) {
        let Ok(settings) = PreparedSettings::from_snapshot(&config.settings, self.basis) else {
            log::error!("Ignoring saved chart with an invalid panel composition");
            return;
        };

        self.selected_preset = config.selected_preset;
        self.drawings.clear_history();
        let empty_store = data::TickerStore::default();
        self.apply_shared_settings(settings, &empty_store);

        self.drawing_sidebar_visible = config.drawing_sidebar_visible;
        self.drawings.floating_toolbar =
            toolbar::FloatingToolbarState::from_position(config.floating_toolbar_position);
        self.drawings.tools =
            DrawingTools::from_parts(config.active_drawing_tool, config.drawings.clone());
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

        self.indicators.allow_partial_rebuilds();
        self.refresh_indicator_presentation(ticker_store);
        self.render_invalidation.invalidate();
    }

    pub fn apply_settings_snapshot(
        &mut self,
        snapshot: &SettingsSnapshot,
        ticker_store: &data::TickerStore,
    ) -> Option<Vec<FetchDemand>> {
        let settings = PreparedSettings::from_snapshot(snapshot, self.basis).ok()?;
        self.apply_prepared_settings(settings, ticker_store)
    }

    fn prune_drawings_for_removed_panels(&mut self, removed_panels: Vec<PanelId>) {
        if removed_panels.is_empty() {
            return;
        }

        for panel_id in removed_panels {
            self.drawings.tools.prune_panel_drawings(panel_id);
        }

        self.drawings.clear_history();
    }

    fn apply_prepared_settings(
        &mut self,
        settings: PreparedSettings,
        ticker_store: &data::TickerStore,
    ) -> Option<Vec<FetchDemand>> {
        let previous_panels = self
            .indicators
            .composition
            .panels
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>();
        let removed_panels = previous_panels
            .into_iter()
            .filter(|panel_id| settings.composition.panel(*panel_id).is_none())
            .collect();
        self.prune_drawings_for_removed_panels(removed_panels);

        self.apply_shared_settings(settings, ticker_store);
        self.refresh_indicator_presentation(ticker_store);
        self.reconcile_settings_target(ticker_store);
        self.render_invalidation.invalidate();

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
        let Ok(applied) = PreparedSettings::from_snapshot(settings, self.basis) else {
            return true;
        };
        let mut applied = applied.settings_snapshot().preset_settings();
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

        let prepared =
            PreparedSettings::from_snapshot(&settings.clone().normalized_preset(), self.basis)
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
    ) -> Result<Option<Action>, String> {
        let mut prepared = self.prepare_preset_settings(settings)?;
        prepared
            .composition
            .copy_comparison_layers_from(&self.indicators.composition);
        prepared.studies.edits = self.studies.snapshot().edits;
        self.selected_preset = Some(id);
        Ok(self
            .apply_prepared_settings(prepared, ticker_store)
            .map(Action::RequestFetch))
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
            active_studies: studies.active,
            study_configs: studies.configs,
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
        persisted::Config {
            selected_preset: self.selected_preset,
            settings: self.settings_snapshot(),
            drawings: self.drawings.tools.time_drawings().to_vec(),
            active_drawing_tool: self.drawings.tools.active_tool(),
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
    last_invalidated_at: Instant,
    data_redraw_pending: bool,
}

impl RenderInvalidation {
    fn new() -> Self {
        Self {
            revision: 0,
            last_invalidated_at: Instant::now(),
            data_redraw_pending: false,
        }
    }

    fn revision(&self) -> u64 {
        self.revision
    }

    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.last_invalidated_at = Instant::now();
        self.data_redraw_pending = false;
    }

    fn request_data_redraw(&mut self) {
        self.data_redraw_pending = true;
    }

    fn flush_data_redraw_if_due(&mut self, now: Instant) {
        if self.data_redraw_pending
            && now.saturating_duration_since(self.last_invalidated_at)
                >= MIN_FULL_CACHE_REFRESH_INTERVAL
        {
            self.invalidate();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DataRequirements {
    trades: bool,
    open_interest: bool,
}

pub enum ChartCommand {
    SetBasis(Basis),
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

impl ChartCommand {
    fn indicator_input(command: IndicatorInputCommand) -> Self {
        Self::Indicator(IndicatorCommand::InputChanged(command))
    }

    fn indicator_style(command: IndicatorStyleCommand) -> Self {
        Self::Indicator(IndicatorCommand::StyleChanged(command))
    }
}
