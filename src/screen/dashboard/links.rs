use super::{
    ContentKind, Dashboard, Message, Task, TickerInfo, Timeframe, pane, pane_grid, window,
};
use crate::widget::chart::{CrosshairLink, LinkedCrosshair};
use data::{
    chart::{Basis, kline::SnapshotScope},
    layout::{dashboard::LinkSettings, pane::LinkGroup},
};

enum IntervalSource {
    Selection,
    Reconciliation,
}

impl Dashboard {
    pub(super) fn link_settings(&self, group: Option<LinkGroup>) -> LinkSettings {
        group
            .and_then(|group| self.link_groups.get(&group).copied())
            .unwrap_or_default()
    }

    pub(super) fn crosshair_link(
        &self,
        main: window::Id,
        window: window::Id,
        id: pane_grid::Pane,
        group: Option<LinkGroup>,
    ) -> CrosshairLink {
        if !self.crosshair_enabled(group) {
            return CrosshairLink::Disabled;
        }
        CrosshairLink::Enabled(
            self.crosshair
                .and_then(|(source_window, source_pane, cursor)| {
                    let source = self.get_pane(main, source_window, source_pane)?;
                    let target = self.get_pane(main, window, id)?;
                    ((window, id) != (source_window, source_pane)
                        && source.link_group == group
                        && source.content.kind() == target.content.kind()
                        && source
                            .stream_pair()
                            .is_some_and(|info| info.ticker == cursor.ticker))
                    .then_some(cursor)
                }),
        )
    }

    fn crosshair_enabled(&self, group: Option<LinkGroup>) -> bool {
        group.is_some() && self.link_settings(group).crosshair
    }

    pub(super) fn heatmap_crosshair_effect(
        &self,
        main: window::Id,
        window: window::Id,
        id: pane_grid::Pane,
        can_claim_source: bool,
    ) -> Option<pane::Effect> {
        let previous = self
            .crosshair
            .and_then(|(source_window, source_pane, cursor)| {
                ((source_window, source_pane) == (window, id)).then_some(cursor)
            });
        if previous.is_none() && !can_claim_source {
            return None;
        }

        let state = self.get_pane(main, window, id)?;
        let pane::Content::ShaderHeatmap(heatmap) = &state.content else {
            return None;
        };
        let visible = window != main || self.panes.maximized().is_none_or(|pane| pane == id);
        let next = if visible && self.crosshair_enabled(state.link_group) {
            heatmap.linked_crosshair()
        } else {
            None
        };
        (previous != next).then_some(pane::Effect::CrosshairMoved(next))
    }

    pub(super) fn refresh_crosshair(&mut self, main: window::Id) {
        let Some((window, id, cursor)) = self.crosshair else {
            return;
        };
        if self
            .get_pane(main, window, id)
            .and_then(pane::State::stream_pair)
            .is_none_or(|ticker| ticker.ticker != cursor.ticker)
        {
            self.clear_crosshair();
        } else if let Some(pane::Effect::CrosshairMoved(cursor)) =
            self.heatmap_crosshair_effect(main, window, id, false)
        {
            self.update_crosshair(main, window, id, cursor);
        }
    }

    pub(super) fn update_crosshair(
        &mut self,
        main: window::Id,
        window: window::Id,
        id: pane_grid::Pane,
        cursor: Option<LinkedCrosshair>,
    ) {
        if let Some(cursor) = cursor {
            let visible = window != main || self.panes.maximized().is_none_or(|pane| pane == id);
            if visible
                && self.get_pane(main, window, id).is_some_and(|state| {
                    self.crosshair_enabled(state.link_group)
                        && state
                            .stream_pair()
                            .is_some_and(|info| info.ticker == cursor.ticker)
                })
            {
                self.crosshair = Some((window, id, cursor));
            }
        } else if self
            .crosshair
            .is_some_and(|(w, p, _)| (w, p) == (window, id))
        {
            self.clear_crosshair();
        }
    }

    pub(super) fn clear_crosshair(&mut self) {
        self.crosshair = None;
    }

    pub(super) fn update_links(
        &mut self,
        main: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        settings: LinkSettings,
        store: &data::TickerStore,
    ) -> Task<Message> {
        let Some(state) = self.get_pane(main, window, pane) else {
            return Task::none();
        };
        let Some(group) = state.link_group else {
            return Task::none();
        };
        let kind = state.content.kind();
        let ticker = state.stream_pair();
        let basis = state.chart_basis().map(|basis| (kind, basis));
        let previous = self.link_groups.insert(group, settings).unwrap_or_default();
        if settings.crosshair != previous.crosshair {
            self.clear_crosshair();
        }
        let mut update = pane::ChartDataUpdate::default();
        let mut tasks = Vec::new();
        if settings.ticker
            && !previous.ticker
            && let Some(ticker) = ticker
        {
            tasks.push(self.sync_group_ticker(store, main, group, ticker, &mut update));
        }
        if settings.basis && !previous.basis {
            tasks.push(self.reconcile_basis(main, group, basis, store, &mut update));
        }
        if settings.settings && !previous.settings {
            update.extend(self.reconcile_settings(main, group, (kind, window, pane), store));
        }
        tasks.push(self.refresh_chart_data(main, update));
        Task::batch(tasks)
    }

    pub(super) fn join_group(
        &mut self,
        main: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        group: Option<LinkGroup>,
        store: &data::TickerStore,
    ) -> Task<Message> {
        self.clear_crosshair();
        let Some(state) = self.get_mut_pane(main, window, pane) else {
            return Task::none();
        };
        state.link_group = group;
        let Some(group) = group else {
            return Task::none();
        };
        let kind = state.content.kind();
        let current = state.stream_pair();
        let link = self.link_settings(Some(group));
        let (ticker, basis) = {
            let peers = || {
                self.iter_all_panes(main)
                    .filter(|(w, p, s)| (*w, *p) != (window, pane) && s.link_group == Some(group))
            };
            (
                peers().find_map(|(_, _, s)| s.stream_pair()),
                peers()
                    .filter(|(_, _, s)| s.content.kind() == kind)
                    .find_map(|(_, _, s)| s.chart_basis().map(|basis| (kind, basis))),
            )
        };
        let task = if link.ticker
            && let Some(ticker) = ticker
            && Some(ticker) != current
        {
            self.init_pane(store, main, window, pane, ticker, kind)
        } else {
            Task::none()
        };
        let mut update = if link.settings
            && let Some((_, snapshot)) =
                self.group_settings_source(main, group, kind, None, Some((window, pane)))
        {
            self.apply_settings_snapshot_where(main, &snapshot, store, |w, p, _| {
                (w, p) == (window, pane)
            })
        } else {
            pane::ChartDataUpdate::default()
        };
        let basis_task = self.reconcile_basis(main, group, basis, store, &mut update);
        Task::batch([task, basis_task, self.refresh_chart_data(main, update)])
    }

    pub(super) fn sync_group_ticker(
        &mut self,
        store: &data::TickerStore,
        main: window::Id,
        group: LinkGroup,
        ticker: TickerInfo,
        update: &mut pane::ChartDataUpdate,
    ) -> Task<Message> {
        self.clear_crosshair();
        let targets = self.group_intervals(main, group);
        for (_, _, state) in self
            .iter_all_panes_mut(main)
            .filter(|(_, _, s)| s.link_group == Some(group))
        {
            let kind = state.content.kind();
            if kind != super::ContentKind::Starter && state.stream_pair() != Some(ticker) {
                state.set_content_and_streams(vec![ticker], kind, store);
                update.streams_changed = true;
            }
        }
        if self.link_settings(Some(group)).basis {
            self.apply_intervals(
                main,
                group,
                targets,
                IntervalSource::Reconciliation,
                store,
                update,
            )
        } else {
            Task::none()
        }
    }

    pub(super) fn select_basis(
        &mut self,
        main: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        basis: Basis,
        store: &data::TickerStore,
    ) -> Task<Message> {
        self.clear_crosshair();
        if let Some(state) = self.get_pane(main, window, pane)
            && let Some(group) = state.link_group
            && self.link_settings(Some(group)).basis
        {
            let targets = [(state.content.kind(), basis)];
            let mut update = pane::ChartDataUpdate::default();
            let warnings = self.apply_intervals(
                main,
                group,
                targets,
                IntervalSource::Selection,
                store,
                &mut update,
            );
            return Task::batch([warnings, self.refresh_chart_data(main, update)]);
        }
        let Some(state) = self.get_mut_pane(main, window, pane) else {
            return Task::none();
        };
        let update = state.set_chart_basis(basis, store);
        self.refresh_chart_data(main, update)
    }

    fn group_intervals(&self, main: window::Id, group: LinkGroup) -> Vec<(ContentKind, Basis)> {
        [ContentKind::CandlestickChart, ContentKind::ShaderHeatmap]
            .into_iter()
            .filter_map(|kind| {
                self.iter_all_panes(main)
                    .filter(|(_, _, s)| s.link_group == Some(group) && s.content.kind() == kind)
                    .find_map(|(_, _, s)| s.chart_basis().map(|basis| (kind, basis)))
            })
            .collect()
    }

    pub(super) fn reconcile_basis(
        &mut self,
        main: window::Id,
        group: LinkGroup,
        requested: Option<(ContentKind, Basis)>,
        store: &data::TickerStore,
        update: &mut pane::ChartDataUpdate,
    ) -> Task<Message> {
        if !self.link_settings(Some(group)).basis {
            return Task::none();
        }
        let mut targets = self.group_intervals(main, group);
        if let Some((kind, basis)) = requested
            && let Some(target) = targets.iter_mut().find(|(k, _)| *k == kind)
        {
            target.1 = basis;
        }
        self.apply_intervals(
            main,
            group,
            targets,
            IntervalSource::Reconciliation,
            store,
            update,
        )
    }

    fn common_basis(
        &self,
        main: window::Id,
        group: LinkGroup,
        kind: ContentKind,
        basis: Basis,
    ) -> Option<Basis> {
        let Basis::Time(tf) = basis else {
            return (kind == ContentKind::CandlestickChart).then_some(basis);
        };
        let supported = |candidate| {
            self.iter_all_panes(main)
                .filter(|(_, _, s)| {
                    s.link_group == Some(group)
                        && s.content.kind() == kind
                        && s.chart_basis().is_some()
                })
                .all(|(_, _, s)| s.supports_interval(candidate))
        };
        if supported(tf) {
            return Some(basis);
        }
        let intervals: &[Timeframe] = match kind {
            ContentKind::CandlestickChart => &Timeframe::KLINE,
            ContentKind::ShaderHeatmap => &Timeframe::HEATMAP,
            _ => return None,
        };
        intervals
            .iter()
            .copied()
            .filter(|tf| supported(*tf))
            .min_by_key(|candidate| candidate.to_milliseconds().abs_diff(tf.to_milliseconds()))
            .map(Basis::Time)
    }

    fn apply_intervals(
        &mut self,
        main: window::Id,
        group: LinkGroup,
        targets: impl IntoIterator<Item = (ContentKind, Basis)>,
        source: IntervalSource,
        store: &data::TickerStore,
        update: &mut pane::ChartDataUpdate,
    ) -> Task<Message> {
        let mut warnings = Vec::new();
        for (kind, target) in targets {
            let Some(basis) = self.common_basis(main, group, kind, target) else {
                warnings.push(Task::done(Message::Notification(super::Toast::warn(
                    format!("Linked {kind} panes have no common interval"),
                ))));
                continue;
            };

            if matches!(source, IntervalSource::Selection) && basis != target {
                warnings.push(Task::done(Message::Notification(super::Toast::warn(
                    format!("{target} isn't supported by all linked charts. Disable interval linking to use it on this chart."),
                ))));
            }

            for (_, _, state) in self
                .iter_all_panes_mut(main)
                .filter(|(_, _, s)| s.link_group == Some(group) && s.content.kind() == kind)
            {
                update.extend(state.set_chart_basis(basis, store));
            }
        }
        Task::batch(warnings)
    }

    pub(super) fn sync_selected_preset(
        &mut self,
        main: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        id: uuid::Uuid,
    ) {
        let Some(group) = self.get_pane(main, window, pane).and_then(|s| s.link_group) else {
            return;
        };
        if !self.link_settings(Some(group)).settings {
            return;
        }
        let source = (window, pane);
        for (w, p, peer) in self.iter_all_panes_mut(main) {
            if (w, p) != source
                && peer.link_group == Some(group)
                && let Some(chart) = peer.kline_chart_mut()
            {
                chart.selected_preset = Some(id);
            }
        }
    }

    pub(super) fn sync_pane_settings(
        &mut self,
        main: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        store: &data::TickerStore,
    ) -> pane::ChartDataUpdate {
        let Some(group) = self.get_pane(main, window, pane).and_then(|s| s.link_group) else {
            return pane::ChartDataUpdate::default();
        };
        if !self.link_settings(Some(group)).settings {
            return pane::ChartDataUpdate::default();
        }
        let Some(snapshot) = self
            .get_pane(main, window, pane)
            .and_then(|state| state.settings_snapshot(SnapshotScope::Preset))
        else {
            return pane::ChartDataUpdate::default();
        };
        self.sync_group_settings(main, group, (window, pane), &snapshot, store)
    }

    pub(super) fn group_settings_source(
        &self,
        main: window::Id,
        group: LinkGroup,
        kind: ContentKind,
        preferred: Option<(window::Id, pane_grid::Pane)>,
        excluded: Option<(window::Id, pane_grid::Pane)>,
    ) -> Option<((window::Id, pane_grid::Pane), data::PaneSettingsSnapshot)> {
        let snapshot = |id, state: &pane::State| {
            (Some(id) != excluded
                && state.link_group == Some(group)
                && state.content.kind() == kind)
                .then(|| {
                    state
                        .settings_snapshot(SnapshotScope::Preset)
                        .map(|snapshot| (id, snapshot))
                })
                .flatten()
        };
        preferred
            .and_then(|id| {
                self.get_pane(main, id.0, id.1)
                    .and_then(|state| snapshot(id, state))
            })
            .or_else(|| {
                self.iter_all_panes(main)
                    .find_map(|(w, p, state)| snapshot((w, p), state))
            })
    }

    fn reconcile_settings(
        &mut self,
        main: window::Id,
        group: LinkGroup,
        (source_kind, window, pane): (ContentKind, window::Id, pane_grid::Pane),
        store: &data::TickerStore,
    ) -> pane::ChartDataUpdate {
        let mut update = pane::ChartDataUpdate::default();
        for kind in [
            ContentKind::CandlestickChart,
            ContentKind::ShaderHeatmap,
            ContentKind::Ladder,
            ContentKind::TimeAndSales,
        ] {
            let preferred = (source_kind == kind).then_some((window, pane));
            if let Some((source, snapshot)) =
                self.group_settings_source(main, group, kind, preferred, None)
            {
                update.extend(self.sync_group_settings(main, group, source, &snapshot, store));
            }
        }
        update
    }

    fn sync_group_settings(
        &mut self,
        main: window::Id,
        group: LinkGroup,
        source: (window::Id, pane_grid::Pane),
        snapshot: &data::PaneSettingsSnapshot,
        store: &data::TickerStore,
    ) -> pane::ChartDataUpdate {
        self.apply_settings_snapshot_where(main, snapshot, store, |w, p, peer| {
            (w, p) != source && peer.link_group == Some(group)
        })
    }
}
