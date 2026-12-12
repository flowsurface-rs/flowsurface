use super::profile::{ProfilePlan, ProfileState, TpoEditCommand};
use super::updates::{DataUpdate, DataUpdateEffect};
use crate::widget::chart::kline::studies::{
    BigTradesObject, ProfileBarSource, StudyObject, StudyObjectEvent, TpoInteraction, TpoObject,
    VolumeProfileObject,
};
use crate::widget::chart::kline::{KlineWidget, StudiesLegend, StudyLegendRow};
use data::chart::Basis;
use data::chart::kline::{
    FetchRange, KlineData, SettingsSnapshot, TpoBoundaryEdits, TpoProfileStatus,
};
use data::chart::kline::{KlineStudy, KlineStudyId, SourceConstraint, StudyDataSource};
use exchange::adapter::StreamKind;
use exchange::{TickerInfo, Timeframe, UnixMs};

pub enum StudyCommand {
    Set(Vec<KlineStudy>),
    Toggle(KlineStudy),
    ToggleVisibility(KlineStudyId),
    ToggleAllVisibility,
    ToggleExpansion,
    Remove(KlineStudyId),
    RemoveAll,
}

#[derive(Clone, Copy)]
pub(super) enum StudyChange {
    Unchanged,
    Visual,
    Reconfigure,
}

#[derive(Clone)]
pub(super) struct StudySnapshot {
    pub(super) active: Vec<KlineStudyId>,
    pub(super) configs: Vec<KlineStudy>,
    pub(super) edits: TpoBoundaryEdits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StudyAvailability {
    Available,
    UnsupportedBasis,
    RequiresTradeData,
    SourceConflict(StudyDataSource),
}

pub(super) struct StudyState {
    profiles: ProfileState,
    active: Vec<KlineStudyId>,
    configs: Vec<KlineStudy>,
    legend_expanded: bool,
}

impl Default for StudyState {
    fn default() -> Self {
        Self {
            profiles: ProfileState::default(),
            active: Vec::new(),
            configs: Vec::new(),
            legend_expanded: true,
        }
    }
}

impl StudyState {
    pub(super) fn sync_kline_profiles(
        &mut self,
        basis: Basis,
        data: &KlineData,
        store: &data::TickerStore,
    ) -> bool {
        let plan = self.profile_plan(basis, data);
        plan.kline_source_timeframe.is_some_and(|timeframe| {
            self.profiles
                .sync_kline_profiles(&plan, basis, data, timeframe, store)
        })
    }

    fn active_big_trades_threshold(&self) -> Option<u64> {
        self.active()
            .filter(|study| study.visible())
            .find_map(|study| study.big_trades())
            .map(|config| config.threshold)
    }

    pub(super) fn profile_kline_timeframe(
        &self,
        basis: Basis,
        data: &KlineData,
    ) -> Option<Timeframe> {
        self.profile_plan(basis, data).kline_source_timeframe
    }

    pub(super) fn configure_caches(
        &mut self,
        basis: Basis,
        data: &mut KlineData,
        ticker_store: &data::TickerStore,
    ) {
        let plan = self.profile_plan(basis, data);
        if plan.kline_source_timeframe.is_none() {
            self.profiles.clear_kline_source();
        }
        self.profiles
            .configure_recurring_profiles(&plan, basis, data, ticker_store);
        data.configure_recurring_profile_intervals(&plan.recurring_trade_profiles, ticker_store);
        let big_trades_threshold = self.active_big_trades_threshold();
        data.configure_big_trades_threshold(big_trades_threshold, ticker_store);
        if plan.tpo_study.is_none() {
            self.profiles.clear_tpo_source();
        }
    }

    fn profile_plan(&self, basis: Basis, data: &KlineData) -> ProfilePlan {
        ProfilePlan::new(basis, self.active(), data)
    }

    pub(super) fn rebuild(
        &mut self,
        basis: Basis,
        data: &KlineData,
        now: UnixMs,
        ticker_store: &data::TickerStore,
    ) -> bool {
        let plan = self.profile_plan(basis, data);
        let Some(study) = plan.tpo_study else {
            return self.profiles.clear_tpo_source();
        };
        let price_step = data.tick_size();
        match study.source() {
            StudyDataSource::Kline => {
                let source_timeframe = plan
                    .kline_source_timeframe
                    .expect("Kline TPO requires a Kline source timeframe");
                self.profiles.rebuild_tpo_from_klines(
                    Some(study),
                    data.base_ticker(),
                    price_step,
                    source_timeframe,
                    now,
                    ticker_store,
                )
            }
            StudyDataSource::Trades => {
                let series = data.base_series();
                let shared;
                let trades = if basis.is_time() {
                    if series.is_none_or(|series| !series.time_trades_are_current(ticker_store)) {
                        return false;
                    }
                    shared = ticker_store.time_chart_trades(data.base_ticker());
                    &shared
                } else {
                    series
                        .map(|series| series.tick_trade_log())
                        .unwrap_or_default()
                };
                let trade_sequence_id = series.map(|series| series.trade_sequence_id());

                let profile_status = move |_: UnixMs, end: UnixMs| {
                    if end > now {
                        TpoProfileStatus::Developing
                    } else {
                        TpoProfileStatus::Complete
                    }
                };

                self.profiles.rebuild_tpo_from_trades(
                    Some(study),
                    trades,
                    trade_sequence_id,
                    price_step,
                    now,
                    profile_status,
                )
            }
        }
    }

    pub(super) fn fetch_ranges(
        &mut self,
        basis: Basis,
        data: &KlineData,
        window: Option<(UnixMs, UnixMs)>,
        now: UnixMs,
        store: &data::TickerStore,
    ) -> Vec<(FetchRange, Vec<TickerInfo>)> {
        let plan = self.profile_plan(basis, data);
        let Some(timeframe) = plan.kline_source_timeframe else {
            return Vec::new();
        };
        let ticker = data.base_ticker();
        let windows = self.profiles.kline_fetch_windows(&plan, window, now);
        let visible_span = window
            .map(|(start, end)| end.saturating_diff(start))
            .filter(|span| *span > 0)
            .unwrap_or(Timeframe::D1.to_milliseconds());
        self.profiles
            .configure_source_retention(&windows, visible_span, now, timeframe);
        if !self
            .profiles
            .sync_kline_profiles(&plan, basis, data, timeframe, store)
        {
            self.profiles
                .configure_recurring_profiles(&plan, basis, data, store);
        }

        let Some((retained_start, retained_end)) = self.profiles.profile_source_range(timeframe)
        else {
            return Vec::new();
        };
        let cutoff = now.floor_to(timeframe);
        windows
            .into_iter()
            .flat_map(|(start, end)| {
                let start = start.max(retained_start).floor_to(timeframe);
                let end = end
                    .min(retained_end)
                    .saturating_add(timeframe.to_milliseconds() - 1)
                    .floor_to(timeframe)
                    .min(cutoff);
                store
                    .missing_kline_ranges(ticker, timeframe, start, end)
                    .into_iter()
                    .map(move |(from, to)| {
                        (
                            FetchRange::ProfileKline {
                                timeframe,
                                from,
                                to,
                            },
                            vec![ticker],
                        )
                    })
            })
            .collect()
    }

    pub(super) fn apply_live_kline(
        &mut self,
        basis: Basis,
        data: &KlineData,
        timeframe: Timeframe,
        ticker: TickerInfo,
        time: UnixMs,
        store: &data::TickerStore,
    ) -> bool {
        let plan = self.profile_plan(basis, data);
        ticker == data.base_ticker()
            && plan.kline_source_timeframe == Some(timeframe)
            && self
                .profiles
                .sync_live_kline(&plan, basis, data, timeframe, time, store)
    }

    pub(super) fn configure_widget<'a>(
        &'a self,
        chart: KlineWidget<'a>,
        basis: Basis,
        data: &KlineData,
        trade_data_enabled: bool,
        store: &data::TickerStore,
    ) -> KlineWidget<'a> {
        let plan = self.profile_plan(basis, data);
        let active_studies = self.active();
        let tpo_study = active_studies.clone().find(|study| study.is_tpo_profile());
        let tpo_colors = tpo_study
            .filter(|study| study.visible())
            .and_then(|study| study.tpo_colors());
        let profile_bars = plan
            .kline_source_timeframe
            .and_then(|timeframe| {
                let retained = self.profiles.profile_source_range(timeframe)?;
                Some(ProfileBarSource::Store {
                    timeframe,
                    retained,
                    version: store.kline_version(data.base_ticker(), timeframe),
                })
            })
            .unwrap_or(ProfileBarSource::Empty);
        let chart = if let Some(study) = tpo_study {
            chart.with_study_object(StudyObject::Tpo(TpoObject::new(
                study.id(),
                self.profiles.profiles(),
                self.profiles.edits(),
                tpo_colors,
            )))
        } else {
            chart
        };
        let chart = if active_studies
            .clone()
            .any(|study| study.volume_profile_schedule().is_some())
        {
            chart.with_study_object(StudyObject::VolumeProfiles(VolumeProfileObject::new(
                active_studies.clone().collect(),
                profile_bars,
                self.profiles.recurring_profiles(),
            )))
        } else {
            chart
        };
        let chart = if let Some(config) = active_studies
            .clone()
            .filter(|study| study.visible())
            .find_map(|study| study.big_trades())
        {
            chart.with_study_object(StudyObject::BigTrades(BigTradesObject::new(
                config,
                trade_data_enabled,
            )))
        } else {
            chart
        };

        let study_legend = StudiesLegend {
            expanded: self.legend_expanded(),
            rows: active_studies
                .map(|study| StudyLegendRow {
                    id: study.id(),
                    label: study.to_string(),
                    visible: study.visible(),
                })
                .collect(),
        };

        chart.with_study_legend(study_legend)
    }

    pub(super) fn apply_data_update(
        &mut self,
        update: &DataUpdate<'_>,
        effect: &DataUpdateEffect,
        base_ticker: TickerInfo,
    ) {
        if matches!(effect, DataUpdateEffect::Unchanged) {
            return;
        }
        match update {
            DataUpdate::TickTrades {
                ticker_info,
                trades,
            } if **ticker_info == base_ticker => {
                self.profiles.apply_trade_update(trades);
            }
            _ => {}
        }
    }

    pub(super) fn apply_interaction(
        &mut self,
        event: StudyObjectEvent,
        basis: Basis,
        data: &KlineData,
    ) {
        let command = match event {
            StudyObjectEvent::Tpo(interaction) => match interaction {
                TpoInteraction::SplitAt { boundary } => TpoEditCommand::SplitAt(boundary),
                TpoInteraction::MergeLeft { boundary } => TpoEditCommand::MergeAt(boundary),
                TpoInteraction::MoveBoundary { from, to } => {
                    TpoEditCommand::MoveBoundary { from, to }
                }
                TpoInteraction::Reset { start, end } => TpoEditCommand::Reset { start, end },
            },
        };
        let anchor = self
            .profile_plan(basis, data)
            .tpo_study
            .and_then(|study| study.tpo_anchor())
            .unwrap_or_default();
        self.profiles.apply_edit(command, anchor);
    }

    pub(super) fn additional_streams(&self, basis: Basis, data: &KlineData) -> Vec<StreamKind> {
        let plan = self.profile_plan(basis, data);
        let mut streams = Vec::new();
        if plan.uses_external_kline_source(basis) {
            let profile_timeframe = plan
                .kline_source_timeframe
                .expect("external Kline source requires a timeframe");
            streams.push(StreamKind::Kline {
                ticker_info: data.base_ticker(),
                timeframe: profile_timeframe,
            });
        }
        streams
    }

    pub(super) fn active(&self) -> impl Iterator<Item = KlineStudy> + Clone + '_ {
        self.active
            .iter()
            .filter_map(|id| self.configs.iter().find(|study| study.id() == *id).copied())
    }

    pub(super) fn snapshot(&self) -> StudySnapshot {
        StudySnapshot {
            active: self.active.clone(),
            configs: self.configs.clone(),
            edits: self.profiles.edits().clone(),
        }
    }

    fn legend_expanded(&self) -> bool {
        self.legend_expanded
    }

    pub(super) fn study(&self, id: KlineStudyId) -> Option<KlineStudy> {
        self.active().find(|study| study.id() == id)
    }

    pub(super) fn availability(
        &self,
        study: KlineStudy,
        basis: Basis,
        trade_data_enabled: bool,
    ) -> StudyAvailability {
        if study.normalized_for_basis(basis).is_none() {
            return StudyAvailability::UnsupportedBasis;
        }

        if let SourceConstraint::Exclusive(source) = study.source_constraint()
            && let Some(conflicting) =
                self.active()
                    .find_map(|active| match active.source_constraint() {
                        SourceConstraint::Exclusive(other) if other != source => Some(other),
                        SourceConstraint::Exclusive(_) | SourceConstraint::Independent => None,
                    })
        {
            return StudyAvailability::SourceConflict(conflicting);
        }

        if !trade_data_enabled && study.requires_trade_data() {
            return StudyAvailability::RequiresTradeData;
        }

        StudyAvailability::Available
    }

    pub(super) fn restore_snapshot(&mut self, snapshot: StudySnapshot) {
        self.active = snapshot.active;
        self.configs = snapshot.configs;
        self.profiles.restore_edits(snapshot.edits);
    }

    pub(super) fn set_basis(&mut self, basis: Basis) {
        self.normalize_for_basis(basis);
        self.profiles.invalidate_tpo();
        self.profiles.clear_recurring_profiles();
    }

    pub(super) fn runtime_revision(&self) -> u64 {
        self.profiles.source_revision()
    }

    pub(super) fn requires_trade_data(&self) -> bool {
        self.active().any(|study| study.requires_trade_data())
    }

    fn normalize_for_basis(&mut self, basis: Basis) {
        let snapshot = StudySnapshot {
            active: std::mem::take(&mut self.active),
            configs: std::mem::take(&mut self.configs),
            edits: TpoBoundaryEdits::default(),
        }
        .normalized_for_basis(basis);
        self.active = snapshot.active;
        self.configs = snapshot.configs;
    }

    pub(super) fn apply(
        &mut self,
        command: StudyCommand,
        basis: Basis,
        trade_data_enabled: bool,
    ) -> StudyChange {
        match command {
            StudyCommand::Set(studies) => self.apply_set(studies, basis),
            StudyCommand::Toggle(study) => {
                let is_active = self.active.contains(&study.id());
                let Some(studies) =
                    self.studies_with_active(study, !is_active, basis, trade_data_enabled)
                else {
                    return StudyChange::Unchanged;
                };
                self.apply_set(studies, basis)
            }
            StudyCommand::ToggleVisibility(id) => {
                let Some(index) = self.active.iter().position(|active| *active == id) else {
                    return StudyChange::Unchanged;
                };
                let mut studies = self.active().collect::<Vec<_>>();
                let study = studies[index];
                studies[index] = study.with_visibility(!study.visible());
                self.apply_set(studies, basis)
            }
            StudyCommand::ToggleAllVisibility => {
                let should_show = !self.active().all(|study| study.visible());
                let mut studies = self.active().collect::<Vec<_>>();
                for study in &mut studies {
                    if study.visible() != should_show {
                        *study = study.with_visibility(should_show);
                    }
                }
                self.apply_set(studies, basis)
            }
            StudyCommand::ToggleExpansion => {
                self.legend_expanded = !self.legend_expanded;
                StudyChange::Visual
            }
            StudyCommand::Remove(id) => {
                let original_len = self.active.len();
                self.active.retain(|active| *active != id);
                let changed = self.active.len() != original_len;
                if changed {
                    StudyChange::Reconfigure
                } else {
                    StudyChange::Unchanged
                }
            }
            StudyCommand::RemoveAll => {
                let changed = !self.active.is_empty();
                self.active.clear();
                if changed {
                    StudyChange::Reconfigure
                } else {
                    StudyChange::Unchanged
                }
            }
        }
    }

    pub(super) fn update_configurator(&mut self, study: KlineStudy) -> Option<StudyCommand> {
        let mut studies = self.active().collect::<Vec<_>>();
        let active = studies
            .iter_mut()
            .find(|active| active.is_same_type(study))?;
        *active = study;

        Some(StudyCommand::Set(studies))
    }

    fn apply_set(&mut self, studies: Vec<KlineStudy>, basis: Basis) -> StudyChange {
        let normalized = StudySnapshot::normalized_active(studies, basis);
        let change = if self.active().eq(normalized.iter().copied()) {
            StudyChange::Unchanged
        } else if self.active.len() != normalized.len()
            || normalized
                .iter()
                .zip(self.active())
                .any(|(study, previous)| study.requires_reconfiguration(previous))
        {
            StudyChange::Reconfigure
        } else {
            StudyChange::Visual
        };
        self.remember_configs(&normalized);
        self.active = normalized.iter().map(|study| study.id()).collect();
        change
    }

    fn studies_with_active(
        &self,
        study: KlineStudy,
        is_active: bool,
        basis: Basis,
        trade_data_enabled: bool,
    ) -> Option<Vec<KlineStudy>> {
        if is_active
            && self.availability(study, basis, trade_data_enabled) != StudyAvailability::Available
        {
            return None;
        }

        let mut studies = self.active().collect::<Vec<_>>();
        if is_active {
            let configured = self
                .configs
                .iter()
                .find(|saved| saved.is_same_type(study))
                .copied()
                .unwrap_or(study)
                .with_visibility(true);
            if studies.iter().any(|active| active.is_same_type(configured)) {
                return None;
            }
            studies.retain(|active| !active.same_family(configured));
            studies.push(configured);
        } else {
            let original_len = studies.len();
            studies.retain(|active| !active.is_same_type(study));
            if studies.len() == original_len {
                return None;
            }
        }
        Some(studies)
    }

    fn remember_configs(&mut self, studies: &[KlineStudy]) {
        remember_configs(&mut self.configs, studies);
    }
}

impl StudySnapshot {
    pub(super) fn from_settings(snapshot: &SettingsSnapshot) -> Self {
        Self {
            active: snapshot.active_studies.clone(),
            configs: snapshot.study_configs.clone(),
            edits: snapshot.tpo_profile_edits.clone(),
        }
    }

    pub(super) fn normalized_for_basis(mut self, basis: Basis) -> Self {
        let active = Self::normalized_active(
            self.active
                .iter()
                .filter_map(|id| self.configs.iter().find(|study| study.id() == *id).copied()),
            basis,
        );
        self.configs = Self::normalized_configs(self.configs, basis);
        remember_configs(&mut self.configs, &active);
        self.active = active.iter().map(|study| study.id()).collect();
        self
    }

    pub(super) fn normalized_active(
        studies: impl IntoIterator<Item = KlineStudy>,
        basis: Basis,
    ) -> Vec<KlineStudy> {
        let studies = studies.into_iter().collect::<Vec<_>>();
        let source = studies
            .iter()
            .rev()
            .find_map(|study| match study.source_constraint() {
                SourceConstraint::Exclusive(source) => Some(source),
                SourceConstraint::Independent => None,
            });
        let studies = studies
            .into_iter()
            .filter(|study| match study.source_constraint() {
                SourceConstraint::Exclusive(study_source) => Some(study_source) == source,
                SourceConstraint::Independent => true,
            });

        Self::active_for_families(Self::normalized_configs(studies, basis))
    }

    fn normalized_configs(
        studies: impl IntoIterator<Item = KlineStudy>,
        basis: Basis,
    ) -> Vec<KlineStudy> {
        let mut normalized = Vec::new();
        for study in studies {
            let Some(study) = study.normalized_for_basis(basis) else {
                continue;
            };
            if !normalized
                .iter()
                .any(|existing: &KlineStudy| existing.is_same_type(study))
            {
                normalized.push(study);
            }
        }
        normalized
    }

    fn active_for_families(studies: Vec<KlineStudy>) -> Vec<KlineStudy> {
        let mut active: Vec<KlineStudy> = Vec::new();
        for study in studies {
            active.retain(|existing| !existing.same_family(study));
            active.push(study);
        }
        active
    }
}

fn remember_configs(configs: &mut Vec<KlineStudy>, studies: &[KlineStudy]) {
    for study in studies {
        if let Some(configured) = configs
            .iter_mut()
            .find(|configured| configured.is_same_type(*study))
        {
            *configured = *study;
        } else {
            configs.push(*study);
        }
    }
}
