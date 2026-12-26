use super::settings::presets::{self as preset_editor, Action as PresetEditorAction};
use crate::layout::{ChartResourcesMessage, SharedChartResources};
use data::layout::presets::Library as PresetLibrary;

use super::content::{
    self, Content,
    heatmap::{HeatmapContent, HeatmapShader},
    kline::{Action as KlineAction, ChartCommand, KlineChart},
    ladder::Ladder,
    timesales::TimeAndSales,
};

use crate::widget::chart::{CrosshairLink, LinkedCrosshair};
use crate::{
    connector::fetcher::{self, FetchDemand, FetchKey},
    modal::{
        self, ModifierKind,
        pane::{
            Modal,
            mini_tickers_list::{MiniPanel, RowSelection},
            stack_modal,
        },
    },
    notify::Notifications,
    screen::{
        dashboard::pane::{Action, settings},
        tickers_table::TickersTable,
    },
    style::{self, Icon, icon_text},
    theme::ThemeState,
    widget::{
        self, button_with_tooltip, inspector::InspectorContent, link_group_button,
        press_button_with_tooltip, toast::Toast,
    },
    window::{self, PixelRatio, Window},
};
use data::layout::dashboard::LinkSettings;
use data::{
    PaneSettingsSnapshot, UserTimezone,
    chart::{
        Basis,
        kline::{ChartSettings, SnapshotScope},
    },
    layout::pane::{ContentKind, LinkGroup, PaneSetup, Settings, VisualConfig},
    stream::{PersistStreamKind, ResolvedStream},
};
use exchange::{
    StreamPairKind, TickMultiplier, TickerInfo,
    adapter::{StreamKind, StreamTicksize},
    unit::PriceStep,
};
use iced::{
    Alignment, Element, Length, Renderer, Theme, padding,
    widget::{
        button, center, column, container, pane_grid, pick_list, responsive, row, rule, text,
        tooltip,
    },
};
use std::time::Instant;

#[derive(Debug, Clone)]
pub enum Effect {
    SelectChartBasis(Basis),
    CrosshairMoved(Option<LinkedCrosshair>),
    SwitchTickersInGroup(TickerInfo),
    FocusWidget(iced::widget::Id),
    ScrollWidgets(Vec<(iced::widget::Id, f32)>),
    OpenUrl(String),
    OpenNetworkSettings,
    SharedChartResources(Box<ChartResourcesMessage>),
}

#[derive(Default)]
pub struct ChartDataUpdate {
    pub demands: Vec<FetchDemand>,
    pub streams_changed: bool,
}

impl ChartDataUpdate {
    pub fn extend(&mut self, other: Self) {
        self.demands.extend(other.demands);
        self.streams_changed |= other.streams_changed;
    }
}

#[derive(Default)]
pub struct Update {
    pub action: Option<Effect>,
    pub chart_data: ChartDataUpdate,
    pub settings_changed: bool,
}

impl From<Effect> for Update {
    fn from(action: Effect) -> Self {
        Self {
            action: Some(action),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorPage {
    PaneSettings,
    Indicators,
}

#[derive(Debug, Clone)]
pub enum Message {
    PaneClicked(pane_grid::Pane),
    PaneResized(pane_grid::ResizeEvent),
    PaneDragged(pane_grid::DragEvent),
    ClosePane(pane_grid::Pane),
    SplitPane(pane_grid::Axis, pane_grid::Pane),
    MaximizePane(pane_grid::Pane),
    Restore,
    ReplacePane(pane_grid::Pane),
    Popout,
    Merge,
    SetLinkSettings(pane_grid::Pane, LinkSettings),
    SwitchLinkGroup(pane_grid::Pane, Option<LinkGroup>),
    VisualConfigChanged(pane_grid::Pane, VisualConfig, bool),
    ToggleInspector(pane_grid::Pane, InspectorPage),
    CrosshairMoved(pane_grid::Pane, Option<LinkedCrosshair>),
    PaneEvent(pane_grid::Pane, Event),
}

#[derive(Debug, Clone)]
pub enum Event {
    PresetEditor(preset_editor::Message),
    ShowModal(Modal),
    HideModal,
    ContentSelected(ContentKind),
    KlineInteraction(content::kline::Message),
    HeatmapShaderInteraction(content::heatmap::Message),
    HeatmapBackground(content::heatmap::BackgroundMessage),
    LadderInteraction(content::ladder::Message),
    TimeAndSalesInteraction(content::timesales::Message),
    DeleteNotification(usize),
    Settings(settings::Message),
    StreamModifierChanged(modal::stream::Message),
    MiniTickersListInteraction(modal::pane::mini_tickers_list::Message),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TickMode {
    /// Syncs and drains, then runs gated maintenance: settings flush,
    /// study rebuilds, fetch demands, and indicator recalculation.
    Full,
    /// Syncs and drains only. Maintenance is skipped, as for a pane
    /// hidden under the maximized pane.
    SyncOnly,
}

pub struct State {
    preset_editor: preset_editor::State,
    inspector: Option<InspectorPage>,
    id: uuid::Uuid,
    pub modal: Option<Modal>,
    pub content: Content,
    pub settings: Settings,
    pub notifications: Notifications,
    pub streams: ResolvedStream,
    pub link_group: Option<LinkGroup>,
}

impl State {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_config(
        content: Content,
        streams: Vec<PersistStreamKind>,
        settings: Settings,
        link_group: Option<LinkGroup>,
    ) -> Self {
        Self {
            content,
            settings,
            streams: ResolvedStream::waiting(streams),
            link_group,
            ..Default::default()
        }
    }

    pub fn stream_pair(&self) -> Option<TickerInfo> {
        self.streams.find_ready_map(|stream| match stream {
            StreamKind::Kline { ticker_info, .. } => Some(*ticker_info),
            StreamKind::Depth { ticker_info, .. } => Some(*ticker_info),
            StreamKind::Trades { ticker_info, .. } => Some(*ticker_info),
        })
    }

    pub fn chart_basis(&self) -> Option<Basis> {
        match &self.content {
            Content::ShaderHeatmap(HeatmapContent::Active(chart)) => Some(chart.basis),
            _ => self.kline_chart().map(KlineChart::basis),
        }
    }

    pub fn supports_interval(&self, interval: exchange::Timeframe) -> bool {
        match &self.content {
            Content::ShaderHeatmap(HeatmapContent::Active(chart)) => chart
                .ticker_info
                .exchange()
                .supports_heatmap_timeframe(interval),
            _ => self.kline_chart().is_some_and(|chart| {
                chart.series().iter().all(|series| {
                    series
                        .ticker_info
                        .exchange()
                        .supports_kline_timeframe(interval)
                })
            }),
        }
    }

    pub fn set_chart_basis(&mut self, basis: Basis, store: &data::TickerStore) -> ChartDataUpdate {
        let Some(current) = self.chart_basis() else {
            return ChartDataUpdate::default();
        };
        if let Some(Modal::StreamModifier(modifier)) = &mut self.modal {
            modifier.update_kind_with_basis(basis);
        }
        if current == basis {
            if let Content::Kline {
                chart: Some(chart), ..
            } = &mut self.content
            {
                chart.cancel_jump();
            }
            return ChartDataUpdate::default();
        }
        self.settings.selected_basis = Some(basis);
        if let Content::ShaderHeatmap(HeatmapContent::Active(chart)) = &mut self.content {
            let mut update = ChartDataUpdate::default();
            if let Basis::Time(tf) = basis {
                let depth = self.streams.ready_iter_mut().and_then(|mut streams| {
                    streams.find(|s| matches!(s, StreamKind::Depth { .. }))
                });
                if let Some(StreamKind::Depth {
                    push_freq,
                    ticker_info,
                    ..
                }) = depth
                    && ticker_info.exchange().is_custom_push_freq()
                {
                    let next = exchange::PushFrequency::Custom(tf);
                    update.streams_changed = *push_freq != next;
                    *push_freq = next;
                }
                let subscription = self
                    .streams
                    .ready_iter()
                    .into_iter()
                    .flatten()
                    .find_map(data::store::DepthSubscription::from_stream);
                chart.reconfigure(basis, chart.tick_size(), subscription, store);
            }
            return update;
        }
        let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        else {
            return ChartDataUpdate::default();
        };
        let update = chart.apply_command(ChartCommand::SetBasis(basis), store);
        let applied = chart.basis();
        ChartDataUpdate {
            demands: update.demands,
            streams_changed: self.finish_basis_jump(applied),
        }
    }

    pub(in crate::screen::dashboard) fn finish_basis_jump(&mut self, basis: Basis) -> bool {
        self.settings.selected_basis = Some(basis);
        if let Some(Modal::StreamModifier(modifier)) = &mut self.modal {
            modifier.update_kind_with_basis(basis);
        }
        self.sync_kline_streams()
    }

    fn sync_kline_streams(&mut self) -> bool {
        let Some(desired) = (match &self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(chart.desired_streams()),
            _ => None,
        }) else {
            return false;
        };

        let ResolvedStream::Ready(streams) = &mut self.streams else {
            return false;
        };
        if *streams == desired {
            return false;
        }
        *streams = desired;
        true
    }

    pub fn stream_pair_kind(&self) -> Option<StreamPairKind> {
        let ready_streams = self.streams.ready_iter()?;
        let mut unique = vec![];

        for stream in ready_streams {
            let ticker = stream.ticker_info();
            if !unique.contains(&ticker) {
                unique.push(ticker);
            }
        }

        match unique.len() {
            0 => None,
            1 => Some(StreamPairKind::SingleSource(unique[0])),
            _ => Some(StreamPairKind::MultiSource(unique)),
        }
    }

    pub fn set_content_and_streams(
        &mut self,
        tickers: Vec<TickerInfo>,
        kind: ContentKind,
        ticker_store: &data::TickerStore,
    ) -> Vec<StreamKind> {
        if self.content.kind() != kind {
            self.close_inspector();
            self.settings.selected_basis = None;
            self.settings.tick_multiply = None;
        }

        let base_ticker = tickers[0];
        let prev_base_ticker = self.stream_pair();

        let derived_plan = PaneSetup::new(
            kind,
            base_ticker,
            prev_base_ticker,
            self.settings.selected_basis,
            self.settings.tick_multiply,
        );

        self.settings.selected_basis = derived_plan.basis;
        self.settings.tick_multiply = derived_plan.tick_multiplier;

        let (content, streams) = {
            let depth_stream = |derived_plan: &PaneSetup| StreamKind::Depth {
                ticker_info: derived_plan.ticker_info,
                depth_aggr: derived_plan.depth_aggr,
                push_freq: derived_plan.push_freq,
            };
            let trades_stream = |derived_plan: &PaneSetup| StreamKind::Trades {
                ticker_info: derived_plan.ticker_info,
            };

            match kind {
                ContentKind::CandlestickChart => {
                    let mut tickers = tickers;
                    match derived_plan.basis {
                        Some(Basis::Tick(_)) => tickers.truncate(1),
                        Some(Basis::Time(tf)) if tickers.len() == 1 => {
                            if let Some(chart) = self.kline_chart() {
                                tickers.extend(
                                    chart
                                        .series()
                                        .iter()
                                        .skip(1)
                                        .map(|series| series.ticker_info)
                                        .filter(|info| {
                                            *info != base_ticker
                                                && info.exchange().supports_kline_timeframe(tf)
                                        }),
                                );
                            }
                        }
                        _ => {}
                    }

                    let content =
                        Content::new_kline(&self.content, &tickers, &self.settings, ticker_store);
                    let streams = match &content {
                        Content::Kline {
                            chart: Some(chart), ..
                        } => chart.desired_streams(),
                        _ => Vec::new(),
                    };

                    (content, streams)
                }
                ContentKind::TimeAndSales => {
                    let config = self
                        .settings
                        .visual_config
                        .clone()
                        .and_then(|cfg| cfg.time_and_sales());
                    let content =
                        Content::TimeAndSales(Some(Box::new(TimeAndSales::new(config, &tickers))));

                    let streams = tickers
                        .iter()
                        .map(|ticker_info| StreamKind::Trades {
                            ticker_info: *ticker_info,
                        })
                        .collect();

                    (content, streams)
                }
                ContentKind::Ladder => {
                    let config = self
                        .settings
                        .visual_config
                        .clone()
                        .and_then(|cfg| cfg.ladder());
                    let mut panel =
                        Ladder::new(config, derived_plan.ticker_info, derived_plan.price_step);
                    let depth = depth_stream(&derived_plan);
                    panel.set_depth_subscription(data::store::DepthSubscription::from_stream(
                        &depth,
                    ));
                    panel.sync_depth_from_store(ticker_store);
                    let content = Content::Ladder(Some(Box::new(panel)));

                    let streams = vec![depth, trades_stream(&derived_plan)];

                    (content, streams)
                }
                ContentKind::ShaderHeatmap => {
                    let basis = derived_plan
                        .basis
                        .unwrap_or(Basis::default_heatmap_time(Some(derived_plan.ticker_info)));

                    let config = self
                        .settings
                        .visual_config
                        .clone()
                        .and_then(|cfg| cfg.heatmap());

                    let indicators = self
                        .content
                        .heatmap_indicator_config()
                        .cloned()
                        .unwrap_or_default();
                    let mut chart = HeatmapShader::new(
                        basis,
                        derived_plan.price_step,
                        base_ticker,
                        config,
                        indicators,
                    );
                    let depth = depth_stream(&derived_plan);
                    chart.set_depth_subscription(data::store::DepthSubscription::from_stream(
                        &depth,
                    ));
                    chart.sync_depth_from_store(ticker_store);
                    let content = Content::ShaderHeatmap(HeatmapContent::Active(Box::new(chart)));

                    let streams = vec![depth, trades_stream(&derived_plan)];

                    (content, streams)
                }
                ContentKind::Starter => (Content::Starter, Vec::new()),
            }
        };

        self.content = content;
        self.reconcile_inspector();
        self.streams = ResolvedStream::Ready(streams.clone());

        streams
    }

    fn depth_subscription(&self) -> Option<data::store::DepthSubscription> {
        self.streams
            .ready_iter()
            .into_iter()
            .flatten()
            .find_map(data::store::DepthSubscription::from_stream)
    }

    pub fn collect_active_fetch_keys(&self, keys: &mut rustc_hash::FxHashSet<FetchKey>) {
        self.content.collect_active_fetch_keys(keys);
    }

    fn has_stream(&self) -> bool {
        match &self.streams {
            ResolvedStream::Ready(streams) => !streams.is_empty(),
            ResolvedStream::Waiting { streams, .. } => !streams.is_empty(),
            ResolvedStream::Blocked { streams, .. } => !streams.is_empty(),
        }
    }

    pub fn view<'a>(
        &'a self,
        id: pane_grid::Pane,
        panes: usize,
        is_focused: bool,
        maximized: bool,
        window: window::Id,
        main_window: &'a Window,
        timezone: UserTimezone,
        pixel_ratio: PixelRatio,
        tickers_table: &'a TickersTable,
        theme: &'a ThemeState,
        chart_resources: &'a SharedChartResources,
        link_settings: LinkSettings,
        crosshair: CrosshairLink,
        fetch_coordinator: &'a fetcher::FetchCoordinator,
    ) -> pane_grid::Content<'a, Message, Theme, Renderer> {
        let mut top_left_buttons = if Content::Starter == self.content {
            row![]
        } else {
            row![link_group_button(id, self.link_group, |id| {
                Message::PaneEvent(id, Event::ShowModal(Modal::LinkGroup))
            })]
        };

        if let Some(kind) = self.stream_pair_kind() {
            let (base_ti, extra) = match kind {
                StreamPairKind::MultiSource(list) => (list[0], list.len().saturating_sub(1)),
                StreamPairKind::SingleSource(ti) => (ti, 0),
            };

            let exchange_icon = icon_text(style::venue_icon(base_ti.ticker.exchange.venue()), 14);
            let mut label = base_ti.ticker.display_symbol_and_type().0;
            if base_ti.is_perps() {
                label.push_str(" PERP");
            }
            if extra > 0 {
                label = format!("{label} +{extra}");
            }

            let content = row![
                exchange_icon.align_y(Alignment::Center).line_height(1.4),
                text(label)
                    .size(crate::style::text_size::SECTION)
                    .align_y(Alignment::Center)
                    .line_height(1.4)
            ]
            .align_y(Alignment::Center)
            .spacing(4);

            let tickers_list_btn = button(content)
                .on_press(Message::PaneEvent(
                    id,
                    Event::ShowModal(Modal::MiniTickersList(MiniPanel::new())),
                ))
                .style(|theme, status| {
                    style::button::modifier(
                        theme,
                        status,
                        !matches!(self.modal, Some(Modal::MiniTickersList(_))),
                    )
                })
                .height(widget::PANE_CONTROL_BTN_HEIGHT);

            top_left_buttons = top_left_buttons.push(tickers_list_btn);
        } else if !matches!(self.content, Content::Starter) && !self.has_stream() {
            let content = row![
                text("Choose a ticker")
                    .size(crate::style::text_size::EMPHASIS)
                    .align_y(Alignment::Center)
                    .line_height(1.4)
            ]
            .align_y(Alignment::Center);

            let tickers_list_btn = button(content)
                .on_press(Message::PaneEvent(
                    id,
                    Event::ShowModal(Modal::MiniTickersList(MiniPanel::new())),
                ))
                .style(|theme, status| {
                    style::button::modifier(
                        theme,
                        status,
                        !matches!(self.modal, Some(Modal::MiniTickersList(_))),
                    )
                })
                .height(widget::PANE_CONTROL_BTN_HEIGHT);

            top_left_buttons = top_left_buttons.push(tickers_list_btn);
        }

        let modifier: Option<modal::stream::Modifier> = self.modal.clone().and_then(|m| {
            if let Modal::StreamModifier(modifier) = m {
                Some(modifier)
            } else {
                None
            }
        });

        let compact_controls = if self.modal == Some(Modal::Controls) {
            Some(
                container(self.view_controls(id, panes, maximized, window != main_window.id))
                    .style(style::chart_modal)
                    .into(),
            )
        } else {
            None
        };

        let uninitialized_base = |kind: ContentKind| -> Element<'a, Message> {
            match &self.streams {
                ResolvedStream::Waiting { streams, .. } if !streams.is_empty() => {
                    center(text("Waiting for metadata…").size(crate::style::text_size::TITLE))
                        .into()
                }
                ResolvedStream::Ready(streams) if !streams.is_empty() => center(
                    text("Waiting for pane initialization...").size(crate::style::text_size::TITLE),
                )
                .into(),
                ResolvedStream::Blocked {
                    streams, reason, ..
                } => {
                    let blocked_exchanges = streams
                        .iter()
                        .map(|s| s.exchange())
                        .collect::<std::collections::BTreeSet<_>>();

                    center(
                        column![
                            text(format!(
                                "Couldn't resolve streams for {}",
                                blocked_exchanges
                                    .iter()
                                    .map(|v| v.to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ))
                            .size(crate::style::text_size::SECTION),
                            text((if reason.is_empty() { "" } else { reason }).to_string())
                                .size(crate::style::text_size::BODY),
                        ]
                        .spacing(8)
                        .align_x(Alignment::Center),
                    )
                    .into()
                }
                _ => {
                    let content = column![
                        text(kind.to_string()).size(crate::style::text_size::TITLE),
                        text("No ticker selected").size(crate::style::text_size::SECTION)
                    ]
                    .spacing(8)
                    .align_x(Alignment::Center);

                    center(content).into()
                }
            }
        };

        let base = match &self.content {
            Content::Starter => {
                let content_picklist =
                    pick_list(ContentKind::ALL, Some(ContentKind::Starter), move |kind| {
                        Message::PaneEvent(id, Event::ContentSelected(kind))
                    });

                let base: Element<_> = widget::toast::Manager::new(
                    center(
                        column![
                            text("Choose a view to get started")
                                .size(crate::style::text_size::TITLE),
                            content_picklist
                        ]
                        .align_x(Alignment::Center)
                        .spacing(12),
                    ),
                    self.notifications.toasts(),
                    Alignment::End,
                    move |msg| Message::PaneEvent(id, Event::DeleteNotification(msg)),
                )
                .into();

                base
            }
            Content::TimeAndSales(panel) => {
                if let Some(panel) = panel {
                    panel.view(timezone).map(move |message| {
                        Message::PaneEvent(id, Event::TimeAndSalesInteraction(message))
                    })
                } else {
                    uninitialized_base(ContentKind::TimeAndSales)
                }
            }
            Content::Ladder(panel) => {
                if let Some(panel) = panel {
                    let basis = self
                        .settings
                        .selected_basis
                        .unwrap_or(Basis::default_heatmap_time(self.stream_pair()));
                    let tick_multiply = self.settings.tick_multiply.unwrap_or(TickMultiplier(1));

                    let stream_pair = self.stream_pair();

                    let exchange = stream_pair.map(|ti| ti.ticker.exchange);
                    let min_ticksize = stream_pair.map(|ti| ti.min_ticksize);

                    let modifiers = ticksize_modifier(
                        id,
                        panel.tick_size(),
                        min_ticksize,
                        tick_multiply,
                        modifier,
                        ModifierKind::Orderbook(basis, tick_multiply),
                        exchange,
                    );

                    top_left_buttons = top_left_buttons.push(modifiers);

                    panel.view(timezone).map(move |message| {
                        Message::PaneEvent(id, Event::LadderInteraction(message))
                    })
                } else {
                    uninitialized_base(ContentKind::Ladder)
                }
            }
            Content::Kline { chart, .. } => {
                if let Some(chart) = chart {
                    let selected_basis = chart.basis();
                    let tick_multiplier = chart.tick_multiplier();
                    let kind = ModifierKind::Candlestick(selected_basis, tick_multiplier);
                    let ticker_info = chart.base_ticker_info();

                    let modifiers = row![
                        basis_modifier(id, selected_basis, modifier, kind),
                        ticksize_modifier(
                            id,
                            tick_multiplier.multiply_with_min_tick_step(ticker_info),
                            Some(ticker_info.min_ticksize),
                            tick_multiplier,
                            modifier,
                            kind,
                            Some(ticker_info.exchange()),
                        ),
                    ]
                    .spacing(4);

                    top_left_buttons = top_left_buttons.push(modifiers);

                    chart
                        .view(
                            timezone,
                            pixel_ratio,
                            theme,
                            self.inspector.is_some(),
                            crosshair,
                            fetch_coordinator,
                        )
                        .map(move |message| match message {
                            content::kline::Message::Chart(
                                widget::chart::kline::KlineWidgetEvent::CrosshairMoved(link),
                            ) => Message::CrosshairMoved(id, link),
                            message => Message::PaneEvent(id, Event::KlineInteraction(message)),
                        })
                } else {
                    uninitialized_base(ContentKind::CandlestickChart)
                }
            }
            Content::ShaderHeatmap(heatmap) => {
                if let HeatmapContent::Active(chart) = heatmap {
                    let base = HeatmapShader::view(chart, timezone, pixel_ratio, crosshair).map(
                        move |message| {
                            Message::PaneEvent(id, Event::HeatmapShaderInteraction(message))
                        },
                    );

                    let ticker_info = self.stream_pair();
                    let exchange = ticker_info.as_ref().map(|info| info.ticker.exchange);

                    let basis = self
                        .settings
                        .selected_basis
                        .unwrap_or(Basis::default_heatmap_time(ticker_info));
                    let tick_multiply = self.settings.tick_multiply.unwrap_or(TickMultiplier(5));

                    let kind = ModifierKind::Heatmap(basis, tick_multiply);

                    let min_ticksize = ticker_info.map(|ti| ti.min_ticksize);

                    let modifiers = row![
                        basis_modifier(id, basis, modifier, kind),
                        ticksize_modifier(
                            id,
                            chart.tick_size(),
                            min_ticksize,
                            tick_multiply,
                            modifier,
                            kind,
                            exchange
                        ),
                    ]
                    .spacing(4);

                    top_left_buttons = top_left_buttons.push(modifiers);

                    base
                } else {
                    uninitialized_base(ContentKind::ShaderHeatmap)
                }
            }
        };

        let body = self.compose_stack_view(
            base,
            id,
            compact_controls,
            tickers_table,
            self.inspector_view(id, chart_resources, timezone, fetch_coordinator),
            link_settings,
        );

        let body = column![
            iced::widget::rule::horizontal(1.0).style(style::split_ruler),
            body,
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        let content = pane_grid::Content::new(body)
            .style(move |theme| style::pane_background(theme, is_focused));

        let top_right_buttons = {
            let compact_control = container(
                button(
                    text("...")
                        .size(crate::style::text_size::EMPHASIS)
                        .align_y(Alignment::End),
                )
                .on_press(Message::PaneEvent(id, Event::ShowModal(Modal::Controls)))
                .style(move |theme, status| {
                    style::button::transparent(theme, status, self.modal == Some(Modal::Controls))
                }),
            )
            .align_y(Alignment::Center)
            .padding(4);

            if self.modal == Some(Modal::Controls) {
                pane_grid::Controls::new(compact_control)
            } else {
                pane_grid::Controls::dynamic(
                    self.view_controls(id, panes, maximized, window != main_window.id),
                    compact_control,
                )
            }
        };

        let title_bar = pane_grid::TitleBar::new(
            top_left_buttons
                .padding(padding::left(4))
                .align_y(Alignment::Center)
                .spacing(8)
                .height(Length::Fixed(32.0)),
        )
        .controls(top_right_buttons)
        .style(style::pane_title_bar);

        content.title_bar(if self.modal.is_none() && self.inspector.is_none() {
            title_bar
        } else {
            title_bar.always_show_controls()
        })
    }

    pub fn update(
        &mut self,
        msg: Event,
        chart_settings: &mut ChartSettings,
        presets: &PresetLibrary,
        drawings: &mut content::kline::DrawingLibrary,
        ticker_store: &data::TickerStore,
    ) -> Update {
        let update = self.update_event(msg, chart_settings, presets, drawings, ticker_store);
        self.reconcile_inspector();
        update
    }

    fn update_event(
        &mut self,
        msg: Event,
        chart_settings: &mut ChartSettings,
        presets: &PresetLibrary,
        drawings: &mut content::kline::DrawingLibrary,
        ticker_store: &data::TickerStore,
    ) -> Update {
        match msg {
            Event::PresetEditor(message) => {
                let Content::Kline {
                    chart: Some(chart), ..
                } = &self.content
                else {
                    return Update::default();
                };
                let action = self.preset_editor.update(message, presets, chart);
                return self.apply_preset_editor_action(action, presets, ticker_store);
            }
            Event::ShowModal(requested_modal) => {
                return Update {
                    action: self.show_modal_with_focus(requested_modal),
                    ..Update::default()
                };
            }
            Event::HideModal => {
                self.modal = None;
            }
            Event::ContentSelected(kind) => {
                self.close_inspector();
                self.content = Content::placeholder(kind);
                self.settings.visual_config = None;

                if !matches!(kind, ContentKind::Starter) {
                    self.streams = ResolvedStream::waiting(vec![]);
                    let modal = Modal::MiniTickersList(MiniPanel::new());

                    if let Some(effect) = self.show_modal_with_focus(modal) {
                        return effect.into();
                    }
                }
            }
            Event::KlineInteraction(message) => {
                if matches!(
                    message,
                    content::kline::Message::Chart(
                        widget::chart::kline::KlineWidgetEvent::EscapePressed
                    )
                ) && (self.modal.take().is_some() || self.go_back())
                {
                    return Update::default();
                }
                let update = match &mut self.content {
                    Content::Kline { chart: Some(c), .. } => {
                        c.update(message, chart_settings, drawings, ticker_store)
                    }
                    _ => return Update::default(),
                };
                return self.finish_kline_action(update);
            }
            Event::Settings(message) => return self.update_settings(message),
            Event::LadderInteraction(message) => {
                if let Content::Ladder(Some(panel)) = &mut self.content {
                    panel.update(message);
                }
            }
            Event::TimeAndSalesInteraction(message) => {
                if let Content::TimeAndSales(Some(panel)) = &mut self.content {
                    panel.update(message);
                }
            }
            Event::DeleteNotification(idx) => {
                self.notifications.remove(idx);
            }
            Event::StreamModifierChanged(message) => {
                if let Some(Modal::StreamModifier(mut modifier)) = self.modal.take() {
                    let mut update = Update::default();

                    if let Some(action) = modifier.update(message) {
                        match action {
                            modal::stream::Action::TabSelected(tab) => {
                                modifier.tab = tab;
                            }
                            modal::stream::Action::TicksizeSelected(tm) => {
                                modifier.update_kind_with_multiplier(tm);
                                self.settings.tick_multiply = Some(tm);

                                if let Some(ticker) = self.stream_pair() {
                                    match &mut self.content {
                                        Content::Ladder(Some(p)) => {
                                            p.set_tick_size(tm.multiply_with_min_tick_step(ticker));
                                        }
                                        Content::Kline { chart: Some(c), .. } => {
                                            let _ = c.apply_command(
                                                ChartCommand::SetTickMultiplier { multiplier: tm },
                                                ticker_store,
                                            );
                                        }
                                        _ => {}
                                    }
                                }

                                let is_client = self
                                    .stream_pair()
                                    .map(|ti| ti.exchange().is_depth_client_aggr())
                                    .unwrap_or(false);

                                let ticksize = if is_client {
                                    StreamTicksize::Client
                                } else {
                                    StreamTicksize::ServerSide(tm)
                                };
                                if let Some(streams) = self.streams.ready_iter_mut() {
                                    for stream in streams {
                                        if let StreamKind::Depth { depth_aggr, .. } = stream
                                            && *depth_aggr != ticksize
                                        {
                                            *depth_aggr = ticksize;
                                            update.chart_data.streams_changed = true;
                                        }
                                    }
                                }
                                let subscription = self.depth_subscription();
                                match &mut self.content {
                                    Content::Ladder(Some(panel)) => {
                                        panel.set_depth_subscription(subscription);
                                        panel.sync_depth_from_store(ticker_store);
                                    }
                                    Content::ShaderHeatmap(HeatmapContent::Active(chart)) => {
                                        chart.reconfigure(
                                            chart.basis,
                                            tm.multiply_with_min_tick_step(chart.ticker_info),
                                            subscription,
                                            ticker_store,
                                        );
                                    }
                                    _ => {}
                                }
                            }
                            modal::stream::Action::BasisSelected(new_basis) => {
                                self.modal = Some(Modal::StreamModifier(modifier));
                                return Effect::SelectChartBasis(new_basis).into();
                            }
                        }
                    }

                    self.modal = Some(Modal::StreamModifier(modifier));

                    return update;
                }
            }
            Event::HeatmapShaderInteraction(message) => {
                if let Content::ShaderHeatmap(HeatmapContent::Active(chart)) = &mut self.content {
                    chart.update(message);
                }
            }
            Event::HeatmapBackground(message) => {
                if let Content::ShaderHeatmap(HeatmapContent::Active(chart)) = &mut self.content {
                    chart.update_background(message, ticker_store);
                }
            }
            Event::MiniTickersListInteraction(message) => {
                if let Some(Modal::MiniTickersList(ref mut mini_panel)) = self.modal
                    && let Some(action) = mini_panel.update(message)
                {
                    self.modal = Some(Modal::MiniTickersList(mini_panel.clone()));

                    let crate::modal::pane::mini_tickers_list::Action::RowSelected(sel) = action;
                    match sel {
                        RowSelection::Add(_) | RowSelection::Remove(_)
                            if matches!(self.content, Content::TimeAndSales(Some(_))) =>
                        {
                            let streams_changed = self.change_timesales_ticker(sel);
                            return Update {
                                chart_data: ChartDataUpdate {
                                    streams_changed,
                                    ..ChartDataUpdate::default()
                                },
                                ..Update::default()
                            };
                        }
                        RowSelection::Add(ti) => {
                            if let Content::Kline { chart: Some(c), .. } = &mut self.content {
                                if matches!(c.basis(), Basis::Tick(_)) {
                                    return Update::default();
                                }

                                let update = c.apply_command(
                                    ChartCommand::AddTicker { ticker_info: ti },
                                    ticker_store,
                                );
                                return self.finish_kline_action(update);
                            }
                        }
                        RowSelection::Remove(ti) => {
                            if let Content::Kline { chart: Some(c), .. } = &mut self.content {
                                let update = c.apply_command(
                                    ChartCommand::RemoveTicker { ticker_info: ti },
                                    ticker_store,
                                );
                                return self.finish_kline_action(update);
                            }
                        }
                        RowSelection::Switch(ti) => {
                            return Effect::SwitchTickersInGroup(ti).into();
                        }
                    }
                }
            }
        }
        Update::default()
    }

    fn change_timesales_ticker(&mut self, selection: RowSelection) -> bool {
        let ResolvedStream::Ready(streams) = &mut self.streams else {
            return false;
        };
        match selection {
            RowSelection::Add(ticker_info) => {
                if streams
                    .iter()
                    .any(|stream| stream.ticker_info().ticker == ticker_info.ticker)
                {
                    return false;
                }
                streams.push(StreamKind::Trades { ticker_info });
            }
            RowSelection::Remove(ticker_info) => {
                if streams
                    .first()
                    .is_some_and(|stream| stream.ticker_info().ticker == ticker_info.ticker)
                {
                    return false;
                }
                let previous_len = streams.len();
                streams.retain(|stream| stream.ticker_info().ticker != ticker_info.ticker);
                if streams.len() == previous_len {
                    return false;
                }
            }
            RowSelection::Switch(_) => return false,
        }

        if let Content::TimeAndSales(Some(panel)) = &mut self.content {
            let tickers: Vec<_> = streams.iter().map(|stream| stream.ticker_info()).collect();
            panel.set_sources(&tickers);
        }
        true
    }

    fn update_settings(&mut self, message: settings::Message) -> Update {
        let settings_changed = match (message, &mut self.content) {
            (
                settings::Message::HeatmapIndicator(message),
                Content::ShaderHeatmap(HeatmapContent::Active(chart)),
            ) => chart.update_indicator_settings(message),
            _ => false,
        };
        Update {
            settings_changed,
            ..Update::default()
        }
    }

    fn kline_chart(&self) -> Option<&KlineChart> {
        match &self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(chart),
            _ => None,
        }
    }

    pub fn kline_chart_mut(&mut self) -> Option<&mut KlineChart> {
        match &mut self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(chart),
            _ => None,
        }
    }

    pub fn drawing_tool_state(&self) -> Option<super::DrawingToolState> {
        self.kline_chart().map(KlineChart::drawing_tool_state)
    }

    fn supports_inspector(&self, page: InspectorPage) -> bool {
        match &self.content {
            Content::Kline { chart: Some(_), .. } => true,
            Content::ShaderHeatmap(HeatmapContent::Active(_))
            | Content::TimeAndSales(Some(_))
            | Content::Ladder(Some(_)) => page == InspectorPage::PaneSettings,
            _ => false,
        }
    }

    fn set_inspector(&mut self, page: Option<InspectorPage>) {
        self.inspector = page.filter(|page| self.supports_inspector(*page));
    }

    pub fn toggle_inspector(&mut self, page: InspectorPage) -> Option<iced::widget::Id> {
        self.set_inspector((self.inspector != Some(page)).then_some(page));
        (self.inspector == Some(InspectorPage::Indicators))
            .then(|| self.indicators_sidebar_focus_id())
            .flatten()
    }

    pub fn close_inspector(&mut self) -> bool {
        let was_open = self.inspector.is_some();
        if was_open {
            self.set_inspector(None);
        }
        was_open
    }

    fn reconcile_inspector(&mut self) {
        if self
            .inspector
            .is_some_and(|page| !self.supports_inspector(page))
        {
            self.close_inspector();
        }
    }

    fn inspector_view<'a>(
        &'a self,
        pane: pane_grid::Pane,
        chart_resources: &'a SharedChartResources,
        timezone: UserTimezone,
        fetcher: &'a fetcher::FetchCoordinator,
    ) -> Option<Element<'a, Message>> {
        let page = self.inspector?;
        if !self.supports_inspector(page) {
            return None;
        }

        let title = match page {
            InspectorPage::PaneSettings => "Pane settings".to_owned(),
            InspectorPage::Indicators => self.kline_chart()?.indicator_browser_title().to_owned(),
        };

        let close = button(icon_text(Icon::Close, 14))
            .style(|theme, status| style::button::transparent(theme, status, false))
            .on_press(Message::ToggleInspector(pane, page));
        let header = row![
            widget::text::title(title)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill),
            close,
        ]
        .align_y(Alignment::Center)
        .spacing(8);

        Some(
            container(column![
                header,
                rule::horizontal(1.0).style(style::split_ruler),
                responsive(move |size| {
                    self.inspector_body_view(
                        pane,
                        page,
                        size.height,
                        chart_resources,
                        timezone,
                        fetcher,
                    )
                    .unwrap_or_else(|| column![].into())
                }),
            ])
            .width(240)
            .height(Length::Fill)
            .padding([4, 8])
            .style(style::chart_sidebar_container)
            .into(),
        )
    }

    fn inspector_body_view<'a>(
        &'a self,
        pane: pane_grid::Pane,
        page: InspectorPage,
        available_height: f32,
        chart_resources: &'a SharedChartResources,
        timezone: UserTimezone,
        fetcher: &'a fetcher::FetchCoordinator,
    ) -> Option<Element<'a, Message>> {
        match page {
            InspectorPage::PaneSettings => Some(
                self.pane_settings_content(pane, chart_resources, timezone, fetcher)?
                    .into_page(available_height),
            ),
            InspectorPage::Indicators => self
                .content
                .indicators_view(pane, chart_resources.indicator_catalog()),
        }
    }

    pub fn indicators_sidebar_focus_id(&self) -> Option<iced::widget::Id> {
        Some(self.kline_chart()?.indicator_browser_focus_id())
    }

    fn view_controls(
        &'_ self,
        pane: pane_grid::Pane,
        total_panes: usize,
        is_maximized: bool,
        is_popout: bool,
    ) -> Element<'_, Message> {
        let control_btn_style = |is_active: bool| {
            move |theme: &Theme, status: button::Status| {
                style::button::transparent(theme, status, is_active)
            }
        };

        let tooltip_pos = tooltip::Position::Bottom;
        let mut buttons = row![];

        if let Some(chart) = self.kline_chart() {
            buttons = buttons.push(press_button_with_tooltip(
                icon_text(Icon::Edit, 12),
                Message::PaneEvent(
                    pane,
                    Event::KlineInteraction(content::kline::Message::ToggleDrawingSidebar),
                ),
                Some("Drawing tools"),
                tooltip_pos,
                control_btn_style(chart.left_sidebar_visible()),
            ));
        }

        for (page, icon, label) in [
            (InspectorPage::Indicators, Icon::ChartOutline, "Indicators"),
            (InspectorPage::PaneSettings, Icon::Cog, "Pane settings"),
        ] {
            if self.supports_inspector(page) {
                buttons = buttons.push(press_button_with_tooltip(
                    icon_text(icon, 12),
                    Message::ToggleInspector(pane, page),
                    Some(label),
                    tooltip_pos,
                    control_btn_style(self.inspector == Some(page)),
                ));
            }
        }

        if window::MULTI_WINDOW_SUPPORTED {
            if is_popout {
                buttons = buttons.push(button_with_tooltip(
                    icon_text(Icon::Popout, 12),
                    Message::Merge,
                    Some("Merge"),
                    tooltip_pos,
                    control_btn_style(is_popout),
                ));
            } else if total_panes > 1 {
                buttons = buttons.push(button_with_tooltip(
                    icon_text(Icon::Popout, 12),
                    Message::Popout,
                    Some("Pop out"),
                    tooltip_pos,
                    control_btn_style(is_popout),
                ));
            }
        }

        if total_panes > 1 {
            let (resize_icon, message) = if is_maximized {
                (Icon::ResizeSmall, Message::Restore)
            } else {
                (Icon::ResizeFull, Message::MaximizePane(pane))
            };

            buttons = buttons.push(button_with_tooltip(
                icon_text(resize_icon, 12),
                message,
                None,
                tooltip_pos,
                control_btn_style(is_maximized),
            ));

            buttons = buttons.push(button_with_tooltip(
                icon_text(Icon::Close, 12),
                Message::ClosePane(pane),
                None,
                tooltip_pos,
                control_btn_style(false),
            ));
        }

        buttons
            .padding(padding::right(4).left(4))
            .spacing(2)
            .align_y(Alignment::Center)
            .height(Length::Fixed(32.0))
            .into()
    }

    fn compose_stack_view<'a>(
        &'a self,
        base: Element<'a, Message>,
        pane: pane_grid::Pane,
        compact_controls: Option<Element<'a, Message>>,
        tickers_table: &'a TickersTable,
        inspector: Option<Element<'a, Message>>,
        link_settings: LinkSettings,
    ) -> Element<'a, Message> {
        let base = if let Some(inspector) = inspector {
            row![
                base,
                rule::vertical(1.0).style(style::split_ruler),
                inspector
            ]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        } else {
            base
        };
        let base = widget::toast::Manager::new(
            base,
            self.notifications.toasts(),
            Alignment::End,
            move |msg| Message::PaneEvent(pane, Event::DeleteNotification(msg)),
        )
        .into();

        let on_blur = Message::PaneEvent(pane, Event::HideModal);

        match &self.modal {
            Some(Modal::LinkGroup) => {
                let content = modal::link_group_modal(
                    self.link_group,
                    link_settings,
                    move |group| Message::SwitchLinkGroup(pane, group),
                    move |settings| Message::SetLinkSettings(pane, settings),
                );

                stack_modal(
                    base,
                    content,
                    on_blur,
                    padding::right(12).left(4),
                    Alignment::Start,
                )
            }
            Some(Modal::StreamModifier(modifier)) => stack_modal(
                base,
                modifier.view(self.stream_pair_kind()).map(move |message| {
                    Message::PaneEvent(pane, Event::StreamModifierChanged(message))
                }),
                Message::PaneEvent(pane, Event::HideModal),
                padding::right(12).left(48),
                Alignment::Start,
            ),
            Some(Modal::MiniTickersList(panel)) => {
                let mini_list = match (&self.content, &self.streams) {
                    (
                        Content::Kline {
                            chart: Some(chart), ..
                        },
                        _,
                    ) if chart.basis().is_time() => panel.view(
                        tickers_table,
                        Some(chart.series().iter().map(|series| series.ticker_info)),
                        self.stream_pair(),
                    ),
                    (Content::TimeAndSales(Some(_)), ResolvedStream::Ready(streams)) => panel.view(
                        tickers_table,
                        Some(streams.iter().map(|stream| stream.ticker_info())),
                        self.stream_pair(),
                    ),
                    _ => panel.view(
                        tickers_table,
                        None::<std::iter::Empty<TickerInfo>>,
                        self.stream_pair(),
                    ),
                }
                .map(move |msg| Message::PaneEvent(pane, Event::MiniTickersListInteraction(msg)));

                let content: Element<_> = container(mini_list)
                    .max_width(260)
                    .padding(16)
                    .style(style::chart_modal)
                    .into();

                stack_modal(
                    base,
                    content,
                    Message::PaneEvent(pane, Event::HideModal),
                    padding::left(12),
                    Alignment::Start,
                )
            }
            Some(Modal::Controls) => stack_modal(
                base,
                if let Some(controls) = compact_controls {
                    controls
                } else {
                    column![].into()
                },
                on_blur,
                padding::left(12),
                Alignment::End,
            ),
            None => base,
        }
    }

    pub fn matches_stream(&self, stream: &StreamKind) -> bool {
        self.streams.matches_stream(stream)
    }

    pub fn go_back(&mut self) -> bool {
        if self.inspector == Some(InspectorPage::PaneSettings) && self.preset_editor.cancel() {
            return true;
        }
        if self.inspector == Some(InspectorPage::Indicators)
            && let Content::Kline {
                chart: Some(chart), ..
            } = &mut self.content
            && chart.indicator_browser_go_back()
        {
            return true;
        }
        if let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
            && chart.go_back()
        {
            return true;
        }
        if self.close_inspector() {
            return true;
        }
        if let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        {
            return chart.handle_escape();
        }
        false
    }

    pub fn pane_settings_content<'a>(
        &'a self,
        pane: pane_grid::Pane,
        chart_resources: &'a SharedChartResources,
        timezone: UserTimezone,
        fetcher: &'a fetcher::FetchCoordinator,
    ) -> Option<InspectorContent<'a, Message>> {
        let mut content = self.content.pane_settings_content(
            pane,
            self.stream_pair(),
            self.settings.selected_basis,
            timezone,
            fetcher,
        )?;
        if let Content::Kline {
            chart: Some(chart), ..
        } = &self.content
        {
            let presets_section = crate::widget::inspector::InspectorSection::titled(
                "Presets",
                self.preset_editor
                    .view(chart_resources.presets(), chart)
                    .map(move |message| Message::PaneEvent(pane, Event::PresetEditor(message))),
            )
            .with_modal_container();

            content.push(presets_section);
        }
        Some(content)
    }

    fn apply_preset_editor_action(
        &mut self,
        action: Option<PresetEditorAction>,
        presets: &PresetLibrary,
        ticker_store: &data::TickerStore,
    ) -> Update {
        match action {
            None => Update::default(),
            Some(PresetEditorAction::FocusWidget(id)) => Effect::FocusWidget(id).into(),
            Some(PresetEditorAction::Command(command)) => {
                Effect::SharedChartResources(Box::new(ChartResourcesMessage::Presets(command)))
                    .into()
            }
            Some(PresetEditorAction::Apply(id)) => {
                self.apply_chart_preset(id, presets, ticker_store)
            }
        }
    }

    fn apply_chart_preset(
        &mut self,
        id: uuid::Uuid,
        presets: &PresetLibrary,
        ticker_store: &data::TickerStore,
    ) -> Update {
        let Some(preset) = presets.get(Some(id)) else {
            self.notifications
                .push(Toast::error("This preset no longer exists."));
            return Update::default();
        };

        let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        else {
            return Update::default();
        };
        let result = chart.apply_preset(id, &preset.settings, ticker_store);

        match result {
            Ok(update) => {
                self.reconcile_inspector();
                self.finish_kline_action(update)
            }
            Err(error) => {
                self.notifications.push(Toast::error(error));
                Update::default()
            }
        }
    }

    pub fn preset_command_completed(&mut self, response: Result<Option<uuid::Uuid>, String>) {
        match response {
            Ok(Some(id)) => {
                if let Content::Kline {
                    chart: Some(chart), ..
                } = &mut self.content
                {
                    chart.selected_preset = Some(id);
                }
            }
            Ok(None) => {}
            Err(error) => self.notifications.push(Toast::error(error)),
        }
        self.preset_editor.command_completed();
    }

    fn finish_kline_action(&mut self, update: content::kline::ChartUpdate) -> Update {
        let action = update.action.map(|action| match action {
            KlineAction::OpenNetworkSettings => Effect::OpenNetworkSettings,
            KlineAction::OpenUrl(url) => Effect::OpenUrl(url),
            KlineAction::FocusWidget(id) => Effect::FocusWidget(id),
            KlineAction::ScrollWidgets(targets) => Effect::ScrollWidgets(targets),
            KlineAction::SharedChartResources(message) => Effect::SharedChartResources(message),
        });
        let streams_changed = self.sync_kline_streams();

        Update {
            action,
            chart_data: ChartDataUpdate {
                demands: update.demands,
                streams_changed,
            },
            settings_changed: update.settings_changed,
        }
    }

    pub fn clear_missing_preset(&mut self, presets: &PresetLibrary) {
        let missing = |selected: Option<uuid::Uuid>| {
            selected.is_some_and(|id| presets.get(Some(id)).is_none())
        };
        if let Content::Kline { chart, layout, .. } = &mut self.content {
            if let Some(chart) = chart
                && missing(chart.selected_preset)
            {
                chart.selected_preset = None;
            }
            if let Some(config) = layout
                && missing(config.selected_preset)
            {
                config.selected_preset = None;
            }
        }
    }

    fn show_modal_with_focus(&mut self, requested_modal: Modal) -> Option<Effect> {
        let should_toggle_close = match (&self.modal, &requested_modal) {
            (Some(Modal::StreamModifier(open)), Modal::StreamModifier(req)) => {
                open.view_mode == req.view_mode
            }
            (Some(open), req) => core::mem::discriminant(open) == core::mem::discriminant(req),
            _ => false,
        };

        if should_toggle_close {
            self.modal = None;
            return None;
        }

        let focus_widget_id = match &requested_modal {
            Modal::MiniTickersList(m) => Some(m.search_box_id.clone()),
            _ => None,
        };

        self.modal = Some(requested_modal);
        focus_widget_id.map(Effect::FocusWidget)
    }

    pub fn park_for_inactive_layout(&mut self) {
        self.content.park();
    }

    pub fn tick(
        &mut self,
        now: Instant,
        pane: pane_grid::Pane,
        ticker_store: &data::TickerStore,
        fetch_coordinator: &fetcher::FetchCoordinator,
        mode: TickMode,
    ) -> (Option<Action>, iced::Task<Message>) {
        let action = self.tick_action(now, ticker_store, mode);
        let task = if mode == TickMode::Full {
            self.content
                .background_task(ticker_store, fetch_coordinator)
                .map(|task| task.map(move |event| Message::PaneEvent(pane, event)))
                .unwrap_or_else(iced::Task::none)
        } else {
            iced::Task::none()
        };
        (action, task)
    }

    fn tick_action(
        &mut self,
        now: Instant,
        ticker_store: &data::TickerStore,
        mode: TickMode,
    ) -> Option<Action> {
        if let Some(streams) = self.streams.due_streams_to_resolve(now) {
            return Some(Action::ResolveStreams(streams));
        }

        if !self.content.initialized() {
            return Some(Action::ResolveContent);
        }

        self.content
            .tick(now, ticker_store, mode)
            .map(Action::Chart)
    }

    pub fn unique_id(&self) -> uuid::Uuid {
        self.id
    }

    pub fn settings_snapshot(&self, scope: SnapshotScope) -> Option<PaneSettingsSnapshot> {
        self.content.settings_snapshot(scope)
    }

    pub fn is_uninitialized_placeholder(&self) -> bool {
        !self.content.initialized() && self.streams.is_empty()
    }

    pub fn set_visual_config(&mut self, config: VisualConfig) -> bool {
        if !self.content.change_visual_config(&config) {
            return false;
        }
        self.settings.visual_config = Some(config);
        true
    }

    pub fn apply_settings_snapshot(
        &mut self,
        snapshot: &PaneSettingsSnapshot,
        scope: SnapshotScope,
        ticker_store: &data::TickerStore,
    ) -> ChartDataUpdate {
        match snapshot {
            PaneSettingsSnapshot::Heatmap(snapshot) => {
                if self.set_visual_config(VisualConfig::Heatmap(snapshot.config))
                    && let Content::ShaderHeatmap(heatmap) = &mut self.content
                {
                    heatmap.set_indicator_config(snapshot.indicators.clone());
                }
            }
            PaneSettingsSnapshot::TimeAndSales(config) => {
                self.set_visual_config(VisualConfig::TimeAndSales(*config));
            }
            PaneSettingsSnapshot::Ladder(config) => {
                self.set_visual_config(VisualConfig::Ladder(*config));
            }
            PaneSettingsSnapshot::Kline {
                settings,
                selected_preset,
            } => {
                let Some(chart) = self.kline_chart_mut() else {
                    return ChartDataUpdate::default();
                };
                let demands = chart
                    .apply_settings_snapshot(settings, *selected_preset, scope, ticker_store)
                    .unwrap_or_default();
                self.reconcile_inspector();
                return ChartDataUpdate {
                    demands,
                    streams_changed: self.sync_kline_streams(),
                };
            }
        }
        ChartDataUpdate::default()
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            preset_editor: preset_editor::State::default(),
            inspector: None,
            id: uuid::Uuid::new_v4(),
            modal: None,
            content: Content::Starter,
            settings: Settings::default(),
            streams: ResolvedStream::waiting(vec![]),
            notifications: Notifications::new(),
            link_group: None,
        }
    }
}

fn ticksize_modifier<'a>(
    id: pane_grid::Pane,
    price_step: PriceStep,
    min_ticksize: Option<exchange::unit::MinTicksize>,
    multiplier: TickMultiplier,
    modifier: Option<modal::stream::Modifier>,
    kind: ModifierKind,
    exchange: Option<exchange::adapter::Exchange>,
) -> Element<'a, Message> {
    let modifier_modal =
        Modal::StreamModifier(modal::stream::Modifier::new(kind).with_ticksize_view(
            price_step,
            min_ticksize,
            multiplier,
            exchange,
        ));

    let is_active = modifier.is_some_and(|m| {
        matches!(
            m.view_mode,
            modal::stream::ViewMode::TicksizeSelection { .. }
        )
    });

    button(text(multiplier.to_string()).align_y(Alignment::Center))
        .style(move |theme, status| style::button::modifier(theme, status, !is_active))
        .on_press(Message::PaneEvent(id, Event::ShowModal(modifier_modal)))
        .height(widget::PANE_CONTROL_BTN_HEIGHT)
        .into()
}

fn basis_modifier<'a>(
    id: pane_grid::Pane,
    selected_basis: Basis,
    modifier: Option<modal::stream::Modifier>,
    kind: ModifierKind,
) -> Element<'a, Message> {
    let modifier_modal = Modal::StreamModifier(
        modal::stream::Modifier::new(kind).with_view_mode(modal::stream::ViewMode::BasisSelection),
    );

    let is_active =
        modifier.is_some_and(|m| m.view_mode == modal::stream::ViewMode::BasisSelection);

    button(text(selected_basis.to_string()).align_y(Alignment::Center))
        .style(move |theme, status| style::button::modifier(theme, status, !is_active))
        .on_press(Message::PaneEvent(id, Event::ShowModal(modifier_modal)))
        .height(widget::PANE_CONTROL_BTN_HEIGHT)
        .into()
}
