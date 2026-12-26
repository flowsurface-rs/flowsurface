mod links;
pub mod pane;

use super::DashboardError;
use crate::layout::{ChartResourcesMessage, SharedChartResources};
use crate::widget::chart::LinkedCrosshair;
use crate::{
    connector::fetcher::{self, FetchDemand, FetchKey},
    screen::tickers_table::TickersTable,
    style,
    theme::ThemeState,
    widget::toast::Toast,
    window::{self, PixelRatio, Window},
};
use data::layout::dashboard::LinkGroups;
use data::{
    UserTimezone,
    chart::kline::{ChartSettings, indicators::manifest},
    layout::{WindowSpec, pane::ContentKind, presets},
    stream::{PersistStreamKind, ResolvedStream},
};
use exchange::{
    PushFrequency, StreamPairKind, TickerInfo, Timeframe,
    adapter::{
        AdapterHandles, Exchange, MAX_KLINE_STREAMS_PER_STREAM, MAX_TRADE_TICKERS_PER_STREAM,
        StreamConfig, StreamKind, StreamTicksize, UniqueStreams,
    },
};

use iced::{
    Element, Length, Subscription, Task, Vector,
    widget::{
        PaneGrid, center, container,
        pane_grid::{self, Configuration},
    },
};
use std::{collections::HashMap, time::Instant, vec};

#[derive(Debug, Clone)]
pub enum Message {
    Pane(window::Id, pane::Message),
    SavePopoutSpecs(HashMap<window::Id, WindowSpec>),
    ErrorOccurred(Option<uuid::Uuid>, DashboardError),
    Notification(Toast),
    DispatchFetches(Vec<FetchDemand>),
    ResolveStreams(uuid::Uuid, Vec<PersistStreamKind>),
    RequestPalette,
}

pub struct Dashboard {
    pub panes: pane_grid::State<pane::State>,
    pub focus: Option<(window::Id, pane_grid::Pane)>,
    pub popout: HashMap<window::Id, (pane_grid::State<pane::State>, WindowSpec)>,
    pub streams: UniqueStreams,
    pub chart_settings: ChartSettings,
    pub link_groups: LinkGroups,
    crosshair: Option<(window::Id, pane_grid::Pane, LinkedCrosshair)>,
    drawing_tool: pane::DrawingToolState,
}

impl Default for Dashboard {
    fn default() -> Self {
        Self {
            panes: pane_grid::State::with_configuration(Self::default_pane_config()),
            focus: None,
            streams: UniqueStreams::default(),
            popout: HashMap::new(),
            chart_settings: ChartSettings::default(),
            link_groups: LinkGroups::default(),
            crosshair: None,
            drawing_tool: pane::DrawingToolState::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    OpenUrlRequested(String),
    OpenNetworkSettings,
    Notification(Toast),
    ResolveStreams {
        pane_id: uuid::Uuid,
        streams: Vec<PersistStreamKind>,
    },
    RequestPalette,
    PresetCommand {
        window: window::Id,
        pane: pane_grid::Pane,
        command: presets::Command,
    },
    IndicatorCatalog(manifest::Message),
}

impl Dashboard {
    pub fn from_config(
        panes: Configuration<pane::State>,
        popout_windows: Vec<(Configuration<pane::State>, WindowSpec)>,
        chart_settings: ChartSettings,
        link_groups: LinkGroups,
    ) -> Self {
        let panes = pane_grid::State::with_configuration(panes);

        let mut popout = HashMap::new();

        if window::MULTI_WINDOW_SUPPORTED {
            for (pane, specs) in popout_windows {
                popout.insert(
                    window::Id::unique(),
                    (pane_grid::State::with_configuration(pane), specs),
                );
            }
        }

        Self {
            panes,
            focus: None,
            streams: UniqueStreams::default(),
            popout,
            chart_settings,
            link_groups,
            crosshair: None,
            drawing_tool: pane::DrawingToolState::default(),
        }
    }

    pub fn load_layout(&mut self, main_window: window::Id) -> Task<Message> {
        debug_assert!(window::MULTI_WINDOW_SUPPORTED || self.popout.is_empty());

        let mut open_popouts_tasks: Vec<Task<Message>> = vec![];
        let mut new_popout = Vec::new();
        let mut keys_to_remove = Vec::new();

        for (old_window_id, (_, specs)) in &self.popout {
            keys_to_remove.push((*old_window_id, *specs));
        }

        // remove keys and open new windows
        for (old_window_id, window_spec) in keys_to_remove {
            let (window, task) = window::open(window::Settings {
                position: window::Position::Specific(window_spec.position()),
                size: window_spec.size(),
                exit_on_close_request: false,
                ..window::settings()
            });

            open_popouts_tasks.push(task.then(|_| Task::none()));

            if let Some((removed_pane, specs)) = self.popout.remove(&old_window_id) {
                new_popout.push((window, (removed_pane, specs)));
            }
        }

        // assign new windows to old panes
        for (window, (pane, specs)) in new_popout {
            self.popout.insert(window, (pane, specs));
        }

        Task::batch(open_popouts_tasks).chain(self.refresh_streams(main_window))
    }

    pub fn update(
        &mut self,
        message: Message,
        main_window: &Window,
        ticker_store: &data::TickerStore,
        presets: &presets::Library,
        drawings: &mut pane::DrawingLibrary,
    ) -> (Task<Message>, Option<Event>) {
        match message {
            Message::SavePopoutSpecs(specs) => {
                for (window_id, new_spec) in specs {
                    if let Some((_, spec)) = self.popout.get_mut(&window_id) {
                        *spec = new_spec;
                    }
                }
            }
            Message::ErrorOccurred(pane_id, err) => match pane_id {
                Some(id) => {
                    if let Some(state) = self.get_mut_pane_state_by_uuid(main_window.id, id) {
                        state.notifications.push(Toast::error(err.to_string()));
                    }
                }
                _ => {
                    return (
                        Task::none(),
                        Some(Event::Notification(Toast::error(err.to_string()))),
                    );
                }
            },
            Message::Pane(window, message) => match message {
                pane::Message::CrosshairMoved(pane, cursor) => {
                    self.update_crosshair(main_window.id, window, pane, cursor);
                }
                pane::Message::PaneClicked(pane) => {
                    self.set_focus(window, pane);
                }
                pane::Message::PaneResized(pane_grid::ResizeEvent { split, ratio }) => {
                    self.panes.resize(split, ratio);
                }
                pane::Message::PaneDragged(event) => {
                    if let pane_grid::DragEvent::Dropped { pane, target } = event {
                        self.panes.drop(pane, target);
                    }
                }
                pane::Message::SplitPane(axis, pane) => {
                    let focus_pane = if let Some((new_pane, _)) =
                        self.panes.split(axis, pane, pane::State::new())
                    {
                        Some(new_pane)
                    } else {
                        None
                    };

                    if let Some(focus_pane) = focus_pane {
                        self.set_focus(window, focus_pane);
                    }
                }
                pane::Message::ClosePane(pane) => {
                    if let Some((_, sibling)) = self.panes.close(pane) {
                        self.set_focus(window, sibling);
                        return (self.refresh_streams(main_window.id), None);
                    }
                }
                pane::Message::MaximizePane(pane) => {
                    self.panes.maximize(pane);
                }
                pane::Message::Restore => {
                    self.panes.restore();
                }
                pane::Message::ReplacePane(pane) => {
                    if let Some(pane) = self.panes.get_mut(pane) {
                        *pane = pane::State::new();
                    }

                    return (self.refresh_streams(main_window.id), None);
                }
                pane::Message::VisualConfigChanged(pane, cfg, to_sync) => {
                    let applied = self
                        .get_mut_pane(main_window.id, window, pane)
                        .is_some_and(|state| state.set_visual_config(cfg));
                    if !applied {
                        return (Task::none(), None);
                    }
                    let update = if to_sync {
                        let Some(snapshot) =
                            self.get_pane(main_window.id, window, pane)
                                .and_then(|state| {
                                    state.settings_snapshot(
                                        data::chart::kline::SnapshotScope::Preset,
                                    )
                                })
                        else {
                            return (Task::none(), None);
                        };
                        self.apply_settings_snapshot_where(
                            main_window.id,
                            &snapshot,
                            ticker_store,
                            |w, p, _| (w, p) != (window, pane),
                        )
                    } else {
                        self.sync_pane_settings(main_window.id, window, pane, ticker_store)
                    };
                    return (self.refresh_chart_data(main_window.id, update), None);
                }
                pane::Message::SetLinkSettings(pane, settings) => {
                    return (
                        self.update_links(main_window.id, window, pane, settings, ticker_store),
                        None,
                    );
                }
                pane::Message::SwitchLinkGroup(pane, group) => {
                    return (
                        self.join_group(main_window.id, window, pane, group, ticker_store),
                        None,
                    );
                }
                pane::Message::Popout => {
                    return (self.popout_pane(main_window), None);
                }
                pane::Message::Merge => {
                    return (self.merge_pane(main_window), None);
                }
                pane::Message::ToggleInspector(pane, page) => {
                    self.set_focus(window, pane);
                    let task = self
                        .get_mut_pane(main_window.id, window, pane)
                        .and_then(|state| state.toggle_inspector(page))
                        .map(iced::widget::operation::focus)
                        .unwrap_or_else(Task::none);
                    return (task, None);
                }
                pane::Message::PaneEvent(pane, event) => {
                    use crate::widget::chart::heatmap::Message as HeatmapMessage;

                    let can_claim_crosshair = match &event {
                        pane::Event::HeatmapShaderInteraction(HeatmapMessage::CursorMoved(
                            Some(_),
                        )) => true,
                        pane::Event::HeatmapShaderInteraction(HeatmapMessage::BoundsChanged {
                            cursor_pos: Some(_),
                            ..
                        }) => self.crosshair.is_none(),
                        _ => false,
                    };
                    let mut chart_settings = self.chart_settings;
                    let mut next_drawing_tool = None;
                    let mut update = self
                        .get_mut_pane(main_window.id, window, pane)
                        .map(|state| {
                            let before = state.drawing_tool_state();
                            let update = state.update(
                                event,
                                &mut chart_settings,
                                presets,
                                drawings,
                                ticker_store,
                            );
                            let after = state.drawing_tool_state();
                            if after != before {
                                next_drawing_tool = after;
                            }
                            update
                        })
                        .unwrap_or_default();
                    self.chart_settings = chart_settings;
                    if let Some(tool_state) = next_drawing_tool
                        && self.drawing_tool != tool_state
                    {
                        self.drawing_tool = tool_state;
                        self.sync_drawing_tool(main_window.id);
                    }
                    let action = update.action.or_else(|| {
                        self.heatmap_crosshair_effect(
                            main_window.id,
                            window,
                            pane,
                            can_claim_crosshair,
                        )
                    });
                    let (task, out_event) = self.dispatch_pane_effect(
                        action,
                        main_window.id,
                        window,
                        pane,
                        ticker_store,
                    );
                    if update.settings_changed {
                        update.chart_data.extend(self.sync_pane_settings(
                            main_window.id,
                            window,
                            pane,
                            ticker_store,
                        ));
                    }
                    let data_task = self.refresh_chart_data(main_window.id, update.chart_data);
                    return (Task::batch([task, data_task]), out_event);
                }
            },
            Message::RequestPalette => {
                return (Task::none(), Some(Event::RequestPalette));
            }
            Message::DispatchFetches(_) => {
                return (Task::none(), None);
            }
            Message::ResolveStreams(pane_id, streams) => {
                return (
                    Task::none(),
                    Some(Event::ResolveStreams { pane_id, streams }),
                );
            }
            Message::Notification(toast) => {
                return (Task::none(), Some(Event::Notification(toast)));
            }
        }

        (Task::none(), None)
    }

    fn new_pane(
        &mut self,
        axis: pane_grid::Axis,
        main_window: &Window,
        pane_state: Option<pane::State>,
    ) -> Task<Message> {
        if self
            .focus
            .filter(|(window, _)| *window == main_window.id)
            .is_some()
        {
            // If there is any focused pane on main window, split it
            return self.split_pane(axis, main_window);
        } else {
            // If there is no focused pane, split the last pane or create a new empty grid
            let pane = self.panes.iter().last().map(|(pane, _)| pane).copied();

            if let Some(pane) = pane {
                let result = self.panes.split(axis, pane, pane_state.unwrap_or_default());

                if let Some((pane, _)) = result {
                    return self.focus_pane(main_window.id, pane);
                }
            } else {
                let (state, pane) = pane_grid::State::new(pane_state.unwrap_or_default());
                self.panes = state;

                return self.focus_pane(main_window.id, pane);
            }
        }

        Task::none()
    }

    pub fn focused_pane(&self, main_window: window::Id) -> Option<&pane::State> {
        let (window, pane) = self.focus?;
        self.get_pane(main_window, window, pane)
    }

    fn set_focus(&mut self, window: window::Id, pane: pane_grid::Pane) {
        self.focus = Some((window, pane));
    }

    pub fn clear_focus(&mut self) {
        self.focus = None;
    }

    fn default_pane_config() -> Configuration<pane::State> {
        Configuration::Split {
            axis: pane_grid::Axis::Vertical,
            ratio: 0.8,
            a: Box::new(Configuration::Split {
                axis: pane_grid::Axis::Horizontal,
                ratio: 0.4,
                a: Box::new(Configuration::Split {
                    axis: pane_grid::Axis::Vertical,
                    ratio: 0.5,
                    a: Box::new(Configuration::Pane(pane::State::default())),
                    b: Box::new(Configuration::Pane(pane::State::default())),
                }),
                b: Box::new(Configuration::Split {
                    axis: pane_grid::Axis::Vertical,
                    ratio: 0.5,
                    a: Box::new(Configuration::Pane(pane::State::default())),
                    b: Box::new(Configuration::Pane(pane::State::default())),
                }),
            }),
            b: Box::new(Configuration::Pane(pane::State::default())),
        }
    }

    fn focus_pane(&mut self, window: window::Id, pane: pane_grid::Pane) -> Task<Message> {
        if self.focus != Some((window, pane)) {
            self.set_focus(window, pane);
        }

        Task::none()
    }

    fn split_pane(&mut self, axis: pane_grid::Axis, main_window: &Window) -> Task<Message> {
        if let Some((window, pane)) = self.focus
            && window == main_window.id
        {
            let result = self.panes.split(axis, pane, pane::State::new());

            if let Some((pane, _)) = result {
                return self.focus_pane(main_window.id, pane);
            }
        }

        Task::none()
    }

    fn popout_pane(&mut self, main_window: &Window) -> Task<Message> {
        if window::MULTI_WINDOW_SUPPORTED
            && let Some((_, id)) = self.focus.take()
            && let Some((pane, _)) = self.panes.close(id)
        {
            let (window, task) = window::open(window::Settings {
                position: main_window
                    .position
                    .map(|point| window::Position::Specific(point + Vector::new(20.0, 20.0)))
                    .unwrap_or_default(),
                exit_on_close_request: false,
                min_size: Some(iced::Size::new(400.0, 300.0)),
                ..window::settings()
            });

            let (state, id) = pane_grid::State::new(pane);
            self.popout.insert(window, (state, WindowSpec::default()));

            return task.then(move |window| {
                Task::done(Message::Pane(window, pane::Message::PaneClicked(id)))
            });
        }

        Task::none()
    }

    fn merge_pane(&mut self, main_window: &Window) -> Task<Message> {
        if let Some((window, pane)) = self.focus.take()
            && let Some(pane_state) = self
                .popout
                .remove(&window)
                .and_then(|(mut panes, _)| panes.panes.remove(&pane))
        {
            let task = self.new_pane(pane_grid::Axis::Horizontal, main_window, Some(pane_state));

            return Task::batch(vec![window::close(window), task]);
        }

        Task::none()
    }

    pub fn get_pane(
        &self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
    ) -> Option<&pane::State> {
        if main_window == window {
            self.panes.get(pane)
        } else {
            self.popout
                .get(&window)
                .and_then(|(panes, _)| panes.get(pane))
        }
    }

    fn get_mut_pane(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
    ) -> Option<&mut pane::State> {
        if main_window == window {
            self.panes.get_mut(pane)
        } else {
            self.popout
                .get_mut(&window)
                .and_then(|(panes, _)| panes.get_mut(pane))
        }
    }

    fn get_mut_pane_state_by_uuid(
        &mut self,
        main_window: window::Id,
        uuid: uuid::Uuid,
    ) -> Option<&mut pane::State> {
        self.iter_all_panes_mut(main_window)
            .find(|(_, _, state)| state.unique_id() == uuid)
            .map(|(_, _, state)| state)
    }

    fn iter_all_panes(
        &self,
        main_window: window::Id,
    ) -> impl Iterator<Item = (window::Id, pane_grid::Pane, &pane::State)> {
        self.panes
            .iter()
            .map(move |(pane, state)| (main_window, *pane, state))
            .chain(self.popout.iter().flat_map(|(window_id, (panes, _))| {
                panes.iter().map(|(pane, state)| (*window_id, *pane, state))
            }))
    }

    fn iter_all_panes_mut(
        &mut self,
        main_window: window::Id,
    ) -> impl Iterator<Item = (window::Id, pane_grid::Pane, &mut pane::State)> {
        self.panes
            .iter_mut()
            .map(move |(pane, state)| (main_window, *pane, state))
            .chain(self.popout.iter_mut().flat_map(|(window_id, (panes, _))| {
                panes
                    .iter_mut()
                    .map(|(pane, state)| (*window_id, *pane, state))
            }))
    }

    pub fn view<'a>(
        &'a self,
        main_window: &'a Window,
        tickers_table: &'a TickersTable,
        timezone: UserTimezone,
        pixel_ratio: PixelRatio,
        theme: &'a ThemeState,
        chart_resources: &'a SharedChartResources,
        fetch_coordinator: &'a fetcher::FetchCoordinator,
    ) -> Element<'a, Message> {
        let pane_grid: Element<_> = PaneGrid::new(&self.panes, |id, pane, maximized| {
            let is_focused = self.focus == Some((main_window.id, id));
            pane.view(
                id,
                self.panes.len(),
                is_focused,
                maximized,
                main_window.id,
                main_window,
                timezone,
                pixel_ratio,
                tickers_table,
                theme,
                chart_resources,
                self.link_settings(pane.link_group),
                self.crosshair_link(main_window.id, main_window.id, id, pane.link_group),
                fetch_coordinator,
            )
        })
        .min_size(240)
        .on_click(pane::Message::PaneClicked)
        .on_drag(pane::Message::PaneDragged)
        .on_resize(8, pane::Message::PaneResized)
        .spacing(6)
        .style(style::pane_grid)
        .into();

        pane_grid.map(move |message| Message::Pane(main_window.id, message))
    }

    pub fn view_window<'a>(
        &'a self,
        window: window::Id,
        main_window: &'a Window,
        tickers_table: &'a TickersTable,
        timezone: UserTimezone,
        pixel_ratio: PixelRatio,
        theme: &'a ThemeState,
        chart_resources: &'a SharedChartResources,
        fetch_coordinator: &'a fetcher::FetchCoordinator,
    ) -> Element<'a, Message> {
        if let Some((state, _)) = self.popout.get(&window) {
            let content = container(
                PaneGrid::new(state, |id, pane, _maximized| {
                    let is_focused = self.focus == Some((window, id));
                    pane.view(
                        id,
                        state.len(),
                        is_focused,
                        false,
                        window,
                        main_window,
                        timezone,
                        pixel_ratio,
                        tickers_table,
                        theme,
                        chart_resources,
                        self.link_settings(pane.link_group),
                        self.crosshair_link(main_window.id, window, id, pane.link_group),
                        fetch_coordinator,
                    )
                })
                .on_click(pane::Message::PaneClicked),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(8);

            Element::new(content).map(move |message| Message::Pane(window, message))
        } else {
            Element::new(center("No pane found for window"))
                .map(move |message| Message::Pane(window, message))
        }
    }

    pub fn go_back(&mut self, main_window: window::Id) -> bool {
        let Some((window, pane)) = self.focus else {
            return false;
        };

        let Some(state) = self.get_mut_pane(main_window, window, pane) else {
            return false;
        };

        if state.modal.is_some() {
            state.modal = None;
            return true;
        }

        state.go_back()
    }

    fn resolve_inherited_settings(
        &self,
        main_window: window::Id,
        window: window::Id,
        selected_pane: pane_grid::Pane,
        content_kind: ContentKind,
        group: Option<data::layout::pane::LinkGroup>,
    ) -> Option<(
        data::PaneSettingsSnapshot,
        data::chart::kline::SnapshotScope,
    )> {
        use data::chart::kline::SnapshotScope;

        group
            .filter(|&group| self.link_settings(Some(group)).settings)
            .and_then(|group| {
                self.group_settings_source(
                    main_window,
                    group,
                    content_kind,
                    None,
                    Some((window, selected_pane)),
                )
            })
            .map(|(_, snapshot)| (snapshot, SnapshotScope::Preset))
            .or_else(|| {
                self.iter_all_panes(main_window).find_map(|(w, p, state)| {
                    ((w, p) != (window, selected_pane) && state.content.kind() == content_kind)
                        .then(|| state.settings_snapshot(SnapshotScope::Inherited))
                        .flatten()
                        .map(|snapshot| (snapshot, SnapshotScope::Inherited))
                })
            })
    }

    fn init_pane(
        &mut self,
        ticker_store: &data::TickerStore,
        main_window: window::Id,
        window: window::Id,
        selected_pane: pane_grid::Pane,
        ticker_info: TickerInfo,
        content_kind: ContentKind,
    ) -> Task<Message> {
        if content_kind == ContentKind::Starter {
            return Task::none();
        }
        self.clear_crosshair();

        let (is_new_kind, should_inherit, group) = {
            let Some(state) = self.get_pane(main_window, window, selected_pane) else {
                return Task::none();
            };
            let is_new_kind = state.content.kind() != content_kind;
            (
                is_new_kind,
                is_new_kind || state.is_uninitialized_placeholder(),
                state.link_group,
            )
        };

        let inherited = should_inherit
            .then(|| {
                self.resolve_inherited_settings(
                    main_window,
                    window,
                    selected_pane,
                    content_kind,
                    group,
                )
            })
            .flatten();

        let demands = {
            let Some(state) = self.get_mut_pane(main_window, window, selected_pane) else {
                return Task::none();
            };

            if is_new_kind {
                state.settings.visual_config = None;
            }

            state.set_content_and_streams(vec![ticker_info], content_kind, ticker_store);

            match inherited {
                Some((snapshot, scope)) => {
                    state
                        .apply_settings_snapshot(&snapshot, scope, ticker_store)
                        .demands
                }
                None => Vec::new(),
            }
        };

        let streams_task = self.refresh_streams(main_window);
        if demands.is_empty() {
            streams_task
        } else {
            Task::batch([
                streams_task,
                self.refresh_chart_data(
                    main_window,
                    pane::ChartDataUpdate {
                        demands,
                        streams_changed: false,
                    },
                ),
            ])
        }
    }

    pub fn init_focused_pane(
        &mut self,
        ticker_store: &data::TickerStore,
        main_window: window::Id,
        ticker_info: TickerInfo,
        content_kind: ContentKind,
    ) -> Task<Message> {
        let initial_pane = if self.focus.is_none() && self.panes.len() == 1 {
            self.panes.iter().next().map(|(pane_id, _)| *pane_id)
        } else {
            None
        };
        if let Some(pane_id) = initial_pane {
            self.set_focus(main_window, pane_id);
        }

        let Some((window, selected_pane)) = self.focus else {
            return Task::done(Message::Notification(Toast::warn(
                "No focused pane found".to_string(),
            )));
        };

        let Some(state) = self.get_pane(main_window, window, selected_pane) else {
            return Task::done(Message::Notification(Toast::warn("No focused pane found")));
        };
        let previous_ticker = state.stream_pair();
        let basis = state
            .chart_basis()
            .map(|basis| (state.content.kind(), basis));
        let mut group = state.link_group;
        if group.is_some()
            && self.link_settings(group).ticker
            && previous_ticker.is_some_and(|previous| previous != ticker_info)
            && let Some(state) = self.get_mut_pane(main_window, window, selected_pane)
        {
            state.link_group = None;
            group = None;
        }

        let task = self.init_pane(
            ticker_store,
            main_window,
            window,
            selected_pane,
            ticker_info,
            content_kind,
        );
        if let Some(group) = group {
            let mut update = pane::ChartDataUpdate::default();
            let warnings =
                self.reconcile_basis(main_window, group, basis, ticker_store, &mut update);
            return Task::batch([task, warnings, self.refresh_chart_data(main_window, update)]);
        }
        task
    }

    pub fn switch_tickers_in_group(
        &mut self,
        ticker_store: &data::TickerStore,
        main_window: window::Id,
        ticker_info: TickerInfo,
    ) -> Task<Message> {
        let initial_pane = if self.focus.is_none() && self.panes.len() == 1 {
            self.panes.iter().next().map(|(pane_id, _)| *pane_id)
        } else {
            None
        };
        if let Some(pane_id) = initial_pane {
            self.set_focus(main_window, pane_id);
        }

        let link_group = self.focus.and_then(|(window, pane)| {
            self.get_pane(main_window, window, pane)
                .and_then(|state| state.link_group)
        });

        if let Some(group) = link_group
            && self.link_settings(link_group).ticker
        {
            let mut update = pane::ChartDataUpdate::default();
            let warnings =
                self.sync_group_ticker(ticker_store, main_window, group, ticker_info, &mut update);
            Task::batch([warnings, self.refresh_chart_data(main_window, update)])
        } else if let Some((window, pane)) = self.focus {
            if let Some(state) = self.get_pane(main_window, window, pane) {
                if state.stream_pair() == Some(ticker_info) {
                    return Task::none();
                }
                let content_kind = state.content.kind();
                self.init_focused_pane(ticker_store, main_window, ticker_info, content_kind)
            } else {
                Task::done(Message::Notification(Toast::warn(
                    "Couldn't get focused pane's content".to_string(),
                )))
            }
        } else {
            Task::done(Message::Notification(Toast::warn(
                "No link group or focused pane found".to_string(),
            )))
        }
    }

    pub fn market_policy(&self, main_window: window::Id) -> crate::connector::market::MarketPolicy {
        let mut policy = crate::connector::market::MarketPolicy {
            active_fetch_keys: self.active_fetch_keys(main_window),
            depths: self.active_depths(main_window),
            ..Default::default()
        };

        for (_, _, pane) in self.iter_all_panes(main_window) {
            for stream in pane.streams.ready_iter().into_iter().flatten() {
                policy.pinned_tickers.insert(stream.ticker_info());
                if let StreamKind::Kline {
                    ticker_info,
                    timeframe,
                } = *stream
                {
                    policy.kline_streams.insert((ticker_info, timeframe));
                }
                if let StreamKind::Trades { ticker_info } = *stream {
                    let retention = policy.trade_streams.entry(ticker_info).or_default();
                    if matches!(pane.content, pane::Content::Kline { .. }) {
                        match pane.chart_basis() {
                            Some(data::chart::Basis::Tick(_)) => {
                                *retention = data::store::TradeRetention::Ticks
                            }
                            _ => {
                                policy.historical_trade_tickers.insert(ticker_info);
                            }
                        }
                    }
                }
            }
            if let pane::Content::ShaderHeatmap(pane::HeatmapContent::Active(chart)) = &pane.content
            {
                policy.retain_heatmap(chart.ticker_info, chart.depth_subscription());
            }
        }
        policy
    }

    pub fn maintenance_demands(
        &mut self,
        store: &data::TickerStore,
        fetcher: &mut fetcher::FetchCoordinator,
        main_window: window::Id,
        basis_changed: &mut bool,
    ) -> crate::connector::market::MaintenanceDemands {
        let maximized = self.panes.maximized();
        let mut demands = crate::connector::market::MaintenanceDemands {
            kline_timeframes: self.all_active_kline_timeframes(main_window),
            ..Default::default()
        };
        for (window, pane, state) in self.iter_all_panes_mut(main_window) {
            if let pane::Content::Kline {
                chart: Some(chart), ..
            } = &mut state.content
            {
                let visible = window != main_window || maximized.is_none_or(|id| id == pane);
                let previous = chart.basis();
                chart.maintain_jump(store, fetcher, &mut demands.jumps);
                chart.collect_trade_history(store, fetcher, visible, &mut demands);
                let current = chart.basis();
                if previous != current {
                    state.finish_basis_jump(current);
                    *basis_changed = true;
                }
            }
        }
        demands
    }

    fn active_fetch_keys(&self, main_window: window::Id) -> rustc_hash::FxHashSet<FetchKey> {
        let mut keys = rustc_hash::FxHashSet::default();
        for (_, _, pane_state) in self.iter_all_panes(main_window) {
            pane_state.collect_active_fetch_keys(&mut keys);
        }
        keys
    }

    fn all_active_kline_timeframes(
        &self,
        main_window: window::Id,
    ) -> rustc_hash::FxHashMap<TickerInfo, rustc_hash::FxHashSet<Timeframe>> {
        let mut by_ticker: rustc_hash::FxHashMap<TickerInfo, rustc_hash::FxHashSet<Timeframe>> =
            rustc_hash::FxHashMap::default();
        for (_, _, pane_state) in self.iter_all_panes(main_window) {
            for stream in pane_state.streams.ready_iter().into_iter().flatten() {
                if let StreamKind::Kline {
                    ticker_info,
                    timeframe,
                } = *stream
                {
                    by_ticker.entry(ticker_info).or_default().insert(timeframe);
                }
            }
        }
        by_ticker
    }

    fn active_depths(
        &self,
        main_window: window::Id,
    ) -> rustc_hash::FxHashMap<data::store::DepthSubscription, data::store::DepthRetention> {
        self.iter_all_panes(main_window)
            .flat_map(|(_, _, pane)| {
                pane.streams
                    .ready_iter()
                    .into_iter()
                    .flatten()
                    .filter_map(data::store::DepthSubscription::from_stream)
                    .map(|depth| (depth, data::store::DepthRetention::Live))
            })
            .collect()
    }

    fn charts_mut(&mut self, main: window::Id) -> impl Iterator<Item = &mut pane::KlineChart> {
        self.iter_all_panes_mut(main)
            .filter_map(|(_, _, state)| match &mut state.content {
                pane::Content::Kline {
                    chart: Some(chart), ..
                } => Some(chart.as_mut()),
                _ => None,
            })
    }

    fn sync_drawing_tool(&mut self, main: window::Id) {
        let drawing_tool = self.drawing_tool;
        for chart in self.charts_mut(main) {
            chart.sync_drawing_tool_state(drawing_tool);
        }
    }

    pub fn sync_drawings(&mut self, main: window::Id, library: &mut pane::DrawingLibrary) {
        for chart in self.charts_mut(main) {
            chart.commit_drawings(library);
        }
        let drawing_tool = self.drawing_tool;
        for chart in self.charts_mut(main) {
            chart.sync_drawings(library);
            chart.sync_drawing_tool_state(drawing_tool);
        }
    }

    pub fn park_for_inactive_layout(
        &mut self,
        main_window: window::Id,
        library: &mut pane::DrawingLibrary,
    ) {
        for chart in self.charts_mut(main_window) {
            chart.park_drawings(library);
        }
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, state)| state.park_for_inactive_layout());
    }

    pub fn tick(
        &mut self,
        now: Instant,
        ticker_store: &data::TickerStore,
        fetch_coordinator: &fetcher::FetchCoordinator,
        main_window: window::Id,
    ) -> (Task<Message>, bool) {
        let mut tasks = vec![];
        let mut streams_changed = false;

        {
            let mut tick_state = |window: window::Id,
                                  pane_id: pane_grid::Pane,
                                  state: &mut pane::State,
                                  mode: pane::TickMode| {
                let (action, indicator_task) =
                    state.tick(now, pane_id, ticker_store, fetch_coordinator, mode);
                match action {
                    Some(pane::Action::Chart(action)) => match action {
                        pane::ChartAction::RequestFetch(demands) => {
                            if !demands.is_empty() {
                                tasks.push(Task::done(Message::DispatchFetches(demands)));
                            }
                        }
                        pane::ChartAction::RequestPalette => {
                            tasks.push(Task::done(Message::RequestPalette));
                        }
                    },
                    Some(pane::Action::ResolveStreams(streams)) => {
                        tasks.push(Task::done(Message::ResolveStreams(
                            state.unique_id(),
                            streams,
                        )));
                    }
                    Some(pane::Action::ResolveContent) => {
                        let prev_streams = state.streams.clone();
                        match state.stream_pair_kind() {
                            Some(StreamPairKind::MultiSource(tickers)) => {
                                state.set_content_and_streams(
                                    tickers,
                                    state.content.kind(),
                                    ticker_store,
                                );
                            }
                            Some(StreamPairKind::SingleSource(ticker)) => {
                                state.set_content_and_streams(
                                    vec![ticker],
                                    state.content.kind(),
                                    ticker_store,
                                );
                            }
                            None => {}
                        }
                        if state.streams != prev_streams {
                            streams_changed = true;
                        }
                    }
                    None => {}
                }

                tasks.push(indicator_task.map(move |message| Message::Pane(window, message)));
            };

            let maximized_pane = self.panes.maximized();
            for (pane_id, state) in self.panes.iter_mut() {
                let mode = match maximized_pane {
                    Some(maximized) if *pane_id != maximized => pane::TickMode::SyncOnly,
                    _ => pane::TickMode::Full,
                };
                tick_state(main_window, *pane_id, state, mode);
            }

            for (window, (popout_state, _)) in self.popout.iter_mut() {
                for (pane_id, state) in popout_state.iter_mut() {
                    tick_state(*window, *pane_id, state, pane::TickMode::Full);
                }
            }
        }

        self.refresh_crosshair(main_window);

        if streams_changed {
            tasks.push(self.refresh_streams(main_window));
        }

        (Task::batch(tasks), streams_changed)
    }

    pub fn resolve_streams(
        &mut self,
        main_window: window::Id,
        pane_id: uuid::Uuid,
        streams: Vec<StreamKind>,
    ) -> Task<Message> {
        if let Some(state) = self.get_mut_pane_state_by_uuid(main_window, pane_id) {
            state.streams = ResolvedStream::Ready(streams.clone());
            if matches!(&state.content, pane::Content::Kline { .. }) {
                state.streams.canonicalize_kline_trade_streams();
            }
        }
        self.refresh_streams(main_window)
    }

    pub fn block_streams(&mut self, main_window: window::Id, pane_id: uuid::Uuid, reason: String) {
        if let Some(state) = self.get_mut_pane_state_by_uuid(main_window, pane_id) {
            match &mut state.streams {
                ResolvedStream::Waiting { streams, .. } => {
                    state.streams = ResolvedStream::Blocked {
                        streams: streams.clone(),
                        reason,
                        last_attempt: None,
                    };
                }
                ResolvedStream::Blocked {
                    reason: old_reason, ..
                } => {
                    *old_reason = reason;
                }
                _ => {}
            }
        }
    }

    pub fn market_subscriptions(&self, handles: &AdapterHandles) -> Subscription<exchange::Event> {
        let unique_streams = self
            .streams
            .combined_used()
            .flat_map(|(exchange, specs)| {
                let mut subs = vec![];

                // Each socket sends one subscription request. Bybit Spot caps it at ten topics.
                let (trade_limit, kline_limit) = match exchange {
                    Exchange::BybitSpot => (10, 10),
                    _ => (MAX_TRADE_TICKERS_PER_STREAM, MAX_KLINE_STREAMS_PER_STREAM),
                };

                if !specs.depth.is_empty() {
                    let depth_subs = specs
                        .depth
                        .iter()
                        .map(|(ticker, aggr, push_freq)| {
                            let tick_mltp = match aggr {
                                StreamTicksize::Client => None,
                                StreamTicksize::ServerSide(tick_mltp) => Some(*tick_mltp),
                            };

                            let config = StreamConfig::new(
                                *ticker,
                                ticker.exchange(),
                                tick_mltp,
                                *push_freq,
                            );

                            let data = (handles.clone(), config);
                            Subscription::run_with(data, |data| data.0.depth_stream(&data.1))
                        })
                        .collect::<Vec<_>>();

                    if !depth_subs.is_empty() {
                        subs.push(Subscription::batch(depth_subs));
                    }
                }

                if !specs.trade.is_empty() {
                    let trade_subs = specs
                        .trade
                        .chunks(trade_limit)
                        .map(|tickers| {
                            let config = StreamConfig::new(
                                tickers.to_vec(),
                                exchange,
                                None,
                                PushFrequency::ServerDefault,
                            );

                            let data = (handles.clone(), config);
                            Subscription::run_with(data, |data| data.0.trade_stream(&data.1))
                        })
                        .collect::<Vec<_>>();

                    if !trade_subs.is_empty() {
                        subs.push(Subscription::batch(trade_subs));
                    }
                }

                if !specs.kline.is_empty() {
                    let mut kline_streams: Vec<(TickerInfo, Timeframe)> =
                        Vec::with_capacity(specs.kline.len());
                    for &(ticker, _) in &specs.kline {
                        let entry = (ticker, Timeframe::M1);
                        if !kline_streams.contains(&entry) {
                            kline_streams.push(entry);
                        }
                    }

                    let kline_subs = kline_streams
                        .chunks(kline_limit)
                        .map(|streams| {
                            let config = StreamConfig::new(
                                streams.to_vec(),
                                exchange,
                                None,
                                PushFrequency::ServerDefault,
                            );

                            let data = (handles.clone(), config);
                            Subscription::run_with(data, |data| data.0.kline_stream(&data.1))
                        })
                        .collect::<Vec<_>>();

                    if !kline_subs.is_empty() {
                        subs.push(Subscription::batch(kline_subs));
                    }
                }

                subs
            })
            .collect::<Vec<Subscription<exchange::Event>>>();

        Subscription::batch(unique_streams)
    }

    pub fn theme_updated(&mut self, main_window: window::Id, theme: &iced_core::Theme) {
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, state)| {
                state.content.update_theme(theme);
            });
    }

    fn apply_settings_snapshot_where(
        &mut self,
        main_window: window::Id,
        snapshot: &data::PaneSettingsSnapshot,
        ticker_store: &data::TickerStore,
        mut matches: impl FnMut(window::Id, pane_grid::Pane, &pane::State) -> bool,
    ) -> pane::ChartDataUpdate {
        let mut update = pane::ChartDataUpdate::default();
        for (window, pane, state) in self.iter_all_panes_mut(main_window) {
            if matches(window, pane, state) {
                update.extend(state.apply_settings_snapshot(
                    snapshot,
                    data::chart::kline::SnapshotScope::Preset,
                    ticker_store,
                ));
            }
        }
        update
    }

    pub fn reconcile_selected_presets(
        &mut self,
        main_window: window::Id,
        presets: &presets::Library,
    ) {
        for (_, _, state) in self.iter_all_panes_mut(main_window) {
            state.clear_missing_preset(presets);
        }
    }

    pub fn preset_command_completed(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        response: Result<Option<uuid::Uuid>, String>,
    ) {
        let selected = response.as_ref().ok().copied().flatten();
        if let Some(state) = self.get_mut_pane(main_window, window, pane) {
            state.preset_command_completed(response);
        }
        if let Some(id) = selected {
            self.sync_selected_preset(main_window, window, pane, id);
        }
    }

    fn refresh_chart_data(
        &mut self,
        main_window: window::Id,
        mut update: pane::ChartDataUpdate,
    ) -> Task<Message> {
        let refresh = if update.streams_changed {
            self.refresh_streams(main_window)
        } else {
            Task::none()
        };
        if update.demands.is_empty() {
            return refresh;
        }

        let mut seen = rustc_hash::FxHashSet::default();
        update
            .demands
            .retain(|demand| seen.insert((demand.key, demand.from, demand.to)));
        Task::done(Message::DispatchFetches(update.demands)).chain(refresh)
    }

    fn dispatch_pane_effect(
        &mut self,
        effect: Option<pane::Effect>,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        ticker_store: &data::TickerStore,
    ) -> (Task<Message>, Option<Event>) {
        match effect {
            Some(pane::Effect::SelectChartBasis(basis)) => (
                self.select_basis(main_window, window, pane, basis, ticker_store),
                None,
            ),
            Some(pane::Effect::CrosshairMoved(link)) => {
                self.update_crosshair(main_window, window, pane, link);
                (Task::none(), None)
            }
            Some(pane::Effect::SwitchTickersInGroup(ticker_info)) => (
                self.switch_tickers_in_group(ticker_store, main_window, ticker_info),
                None,
            ),
            Some(pane::Effect::FocusWidget(id)) => (iced::widget::operation::focus(id), None),
            Some(pane::Effect::ScrollWidgets(targets)) => (
                Task::batch(targets.into_iter().map(|(id, y)| {
                    iced::widget::operation::scroll_to(
                        id,
                        iced::widget::operation::AbsoluteOffset { x: 0.0, y },
                    )
                })),
                None,
            ),
            Some(pane::Effect::OpenNetworkSettings) => {
                (Task::none(), Some(Event::OpenNetworkSettings))
            }
            Some(pane::Effect::OpenUrl(url)) => (Task::none(), Some(Event::OpenUrlRequested(url))),
            Some(pane::Effect::SharedChartResources(message)) => match *message {
                ChartResourcesMessage::Presets(command) => (
                    Task::none(),
                    Some(Event::PresetCommand {
                        window,
                        pane,
                        command,
                    }),
                ),
                ChartResourcesMessage::IndicatorCatalog(message) => {
                    (Task::none(), Some(Event::IndicatorCatalog(message)))
                }
            },
            None => (Task::none(), None),
        }
    }

    pub(crate) fn refresh_streams(&mut self, main_window: window::Id) -> Task<Message> {
        let all_pane_streams = self
            .iter_all_panes(main_window)
            .flat_map(|(_, _, pane_state)| pane_state.streams.ready_iter().into_iter().flatten());
        self.streams = UniqueStreams::from(all_pane_streams);

        Task::none()
    }
}
