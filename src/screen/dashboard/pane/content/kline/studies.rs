use super::profile::{ProfilePlan, ProfileState, TpoEditCommand};
use crate::widget::chart::kline::studies::{
    BigTradesObject, ProfileBarSource, StudyObject, StudyObjectEvent, TpoInteraction, TpoObject,
    VolumeProfileObject,
};
use crate::widget::chart::kline::{KlineWidget, StudiesLegend, StudyLegendRow};
use data::chart::Basis;
use data::chart::kline::{
    FetchRange, KlineData, SettingsSnapshot, TpoBoundaryEdits, TpoProfileStatus,
};
use data::chart::kline::{
    KlineStudy, KlineStudyId, SourceConstraint, StudyDataSource, VolumeProfileSchedule,
};
use exchange::adapter::StreamKind;
use exchange::{TickerInfo, Timeframe, UnixMs};

pub enum StudyCommand {
    Configure(KlineStudy),
    SetVolumeProfileSchedule {
        id: KlineStudyId,
        schedule: VolumeProfileSchedule,
    },
    ResetInputs(KlineStudyId),
    ResetStyle(KlineStudyId),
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
    Membership,
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct StudySettings {
    pub(super) active: Vec<KlineStudyId>,
    pub(super) configs: Vec<KlineStudy>,
}

#[derive(Clone)]
pub(super) struct StudySnapshot {
    pub(super) settings: StudySettings,
    pub(super) edits: TpoBoundaryEdits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StudyAvailability {
    Available,
    UnsupportedBasis,
    RequiresTradeData,
    SourceConflict(StudyDataSource),
}

/// Study entries resolved once at the pane boundary: the same resolved
/// entries register drawable objects on the widget and derive the
/// availability carried by the scene key.
pub(super) struct ResolvedStudies {
    pub(super) availability: Vec<(KlineStudyId, bool)>,
}

pub(super) struct StudyState {
    profiles: ProfileState,
    configured: StudySettings,
    effective: Vec<KlineStudy>,
    legend_expanded: bool,
}

impl Default for StudyState {
    fn default() -> Self {
        Self {
            profiles: ProfileState::default(),
            configured: StudySettings::default(),
            effective: Vec::new(),
            legend_expanded: true,
        }
    }
}

impl StudyState {
    pub(super) fn reconcile_kline_profiles(
        &mut self,
        basis: Basis,
        data: &KlineData,
        store: &data::TickerStore,
    ) -> bool {
        let plan = self.profile_plan(basis, data);
        self.profiles
            .reconcile_kline_profiles(&plan, basis, data, store)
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
            .configure_recurring_profiles(&plan, basis, data);
        data.configure_trade_studies(
            &plan.recurring_trade_profiles,
            self.active_big_trades_threshold(),
            ticker_store,
        );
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
                )
            }
            StudyDataSource::Trades => {
                let profile_status = move |_: UnixMs, end: UnixMs| {
                    if end > now {
                        TpoProfileStatus::Developing
                    } else {
                        TpoProfileStatus::Complete
                    }
                };

                self.profiles.rebuild_tpo_from_trades(
                    ticker_store,
                    Some(study),
                    data,
                    now,
                    profile_status,
                )
            }
        }
    }

    pub(super) fn bounded_trade_windows(&self, window: (UnixMs, UnixMs)) -> Vec<(UnixMs, UnixMs)> {
        use data::chart::kline::VolumeProfileSchedule;
        let mut windows = Vec::new();
        for study in self
            .active()
            .filter(|study| study.source() == StudyDataSource::Trades)
        {
            if let Some(VolumeProfileSchedule::Recurring { interval }) =
                study.volume_profile_schedule()
            {
                windows.push((
                    window.0.floor_to(interval),
                    window
                        .1
                        .saturating_sub(1)
                        .floor_to(interval)
                        .offset_by_timeframe(interval, 1),
                ));
            }
            if let Some(anchor) = study.tpo_anchor() {
                windows.extend(
                    self.profiles
                        .profile_ranges_overlapping(window.0, window.1, anchor),
                );
            }
        }
        windows
    }

    pub(super) fn profile_kline_windows(
        &self,
        basis: Basis,
        data: &KlineData,
        window: Option<(UnixMs, UnixMs)>,
        now: UnixMs,
    ) -> Option<(Timeframe, Vec<(UnixMs, UnixMs)>)> {
        let plan = self.profile_plan(basis, data);
        let timeframe = plan.kline_source_timeframe?;
        let windows = self.profiles.kline_fetch_windows(&plan, window, now);
        Some((timeframe, windows))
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
            .reconcile_kline_profiles(&plan, basis, data, store)
        {
            self.profiles
                .configure_recurring_profiles(&plan, basis, data);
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

    pub(super) fn configure_widget<'a>(
        &'a self,
        chart: KlineWidget<'a>,
        basis: Basis,
        data: &KlineData,
        trades_ready: bool,
    ) -> (KlineWidget<'a>, ResolvedStudies) {
        let plan = self.profile_plan(basis, data);
        let active_studies = self.active();
        let tpo_study = active_studies.clone().find(|study| study.is_tpo_profile());
        let tpo_colors = tpo_study
            .filter(|study| study.visible())
            .and_then(|study| study.tpo_colors());
        let profile_bars = plan.kline_source_timeframe.and_then(|timeframe| {
            let retained = self.profiles.profile_source_range(timeframe)?;
            Some(ProfileBarSource {
                retained,
                bars: self.profiles.bars()?,
            })
        });
        let tpo_view = tpo_study.and_then(|study| self.profiles.tpo_ready_view(&study, data));
        let mut availability = Vec::new();
        if let Some(study) = tpo_study {
            availability.push((study.id(), tpo_view.is_some()));
        }
        let chart = if let (Some(study), Some((profiles, edits))) = (tpo_study, tpo_view) {
            chart.with_study_object(StudyObject::Tpo(TpoObject::new(
                study.id(),
                profiles,
                edits,
                tpo_colors,
            )))
        } else {
            chart
        };
        let ready_profile_studies = active_studies
            .clone()
            .filter(|study| {
                if study.volume_profile_schedule().is_none() {
                    return false;
                }
                match study.source() {
                    StudyDataSource::Kline => profile_bars.is_some(),
                    StudyDataSource::Trades => trades_ready,
                }
            })
            .collect::<Vec<_>>();
        for study in active_studies.clone() {
            if study.volume_profile_schedule().is_some() {
                let ready = ready_profile_studies
                    .iter()
                    .any(|ready| ready.id() == study.id());
                availability.push((study.id(), ready));
            }
        }
        let chart = if !ready_profile_studies.is_empty() {
            chart.with_study_object(StudyObject::VolumeProfiles(VolumeProfileObject::new(
                ready_profile_studies,
                profile_bars,
                self.profiles.recurring_profiles(),
            )))
        } else {
            chart
        };
        let big_trades = active_studies
            .clone()
            .filter(|study| study.visible())
            .find_map(|study| study.big_trades().map(|config| (study.id(), config)));
        let big_trades_entry = big_trades.map(|(id, config)| (id, config, trades_ready));
        if let Some((id, _, ready)) = &big_trades_entry {
            availability.push((*id, *ready));
        }
        let chart = if let Some((_, config, true)) = big_trades_entry {
            chart.with_study_object(StudyObject::BigTrades(BigTradesObject::new(config)))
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

        (
            chart.with_study_legend(study_legend),
            ResolvedStudies { availability },
        )
    }

    pub(super) fn apply_interaction(
        &mut self,
        event: StudyObjectEvent,
        basis: Basis,
        data: &KlineData,
    ) {
        let Some(study) = self.profile_plan(basis, data).tpo_study else {
            return;
        };
        if self.profiles.tpo_ready_view(&study, data).is_none() {
            return;
        }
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
        let anchor = study.tpo_anchor().unwrap_or_default();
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
        self.effective.iter().copied()
    }

    pub(super) fn snapshot(&self) -> StudySnapshot {
        StudySnapshot {
            settings: self.configured.clone(),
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

    pub(super) fn restore_snapshot(&mut self, snapshot: StudySnapshot, basis: Basis) {
        self.configure(snapshot.settings, basis);
        self.profiles.restore_edits(snapshot.edits);
    }

    pub(super) fn set_basis(&mut self, basis: Basis) {
        self.effective = self.configured.resolve(basis);
        self.profiles.invalidate_tpo();
        self.profiles.clear_recurring_profiles();
    }

    pub(super) fn runtime_revision(&self) -> u64 {
        self.profiles.source_revision()
    }

    pub(super) fn requires_trade_data(&self) -> bool {
        self.active().any(|study| study.requires_trade_data())
    }

    pub(super) fn configure(&mut self, settings: StudySettings, basis: Basis) -> StudyChange {
        let effective = settings.resolve(basis);
        let change = if !self
            .active()
            .map(|s| s.id())
            .eq(effective.iter().map(|s| s.id()))
        {
            StudyChange::Membership
        } else if effective
            .iter()
            .zip(self.active())
            .any(|(new, old)| new.requires_reconfiguration(old))
        {
            StudyChange::Reconfigure
        } else if settings != self.configured {
            StudyChange::Visual
        } else {
            StudyChange::Unchanged
        };
        self.configured = settings;
        self.effective = effective;
        change
    }

    pub(super) fn apply(
        &mut self,
        command: StudyCommand,
        basis: Basis,
        trade_data_enabled: bool,
    ) -> StudyChange {
        let mut settings = self.configured.clone();
        match command {
            StudyCommand::Toggle(study) => {
                if settings.active.contains(&study.id()) {
                    settings.active.retain(|id| *id != study.id());
                } else {
                    if self.availability(study, basis, trade_data_enabled)
                        != StudyAvailability::Available
                    {
                        return StudyChange::Unchanged;
                    }
                    let configured = settings
                        .get(study.id())
                        .unwrap_or(study)
                        .with_visibility(true);
                    settings.active = settings
                        .selected()
                        .filter(|s| !conflicts_with(*s, configured))
                        .map(|s| s.id())
                        .collect();
                    settings.active.push(configured.id());
                    settings.remember(configured);
                }
            }
            StudyCommand::Configure(mut study) => {
                let Some(current) = self.study(study.id()) else {
                    return StudyChange::Unchanged;
                };
                // Style edits carry the displayed interval, which may be a basis-specific fallback.
                if let KlineStudy::VolumeProfile { schedule, .. } = &mut study
                    && let Some(saved) = settings
                        .get(current.id())
                        .and_then(|s| s.volume_profile_schedule())
                {
                    *schedule = saved;
                }
                settings.remember(study);
            }
            StudyCommand::SetVolumeProfileSchedule { id, schedule } => {
                if self.study(id).is_none() {
                    return StudyChange::Unchanged;
                }
                if let Some(KlineStudy::VolumeProfile {
                    source,
                    colors,
                    width_percent,
                    opacity_percent,
                    visible,
                    ..
                }) = settings.get(id)
                {
                    settings.remember(KlineStudy::VolumeProfile {
                        source,
                        schedule,
                        colors,
                        width_percent,
                        opacity_percent,
                        visible,
                    });
                }
            }
            StudyCommand::ResetInputs(id) => {
                if self.study(id).is_none() {
                    return StudyChange::Unchanged;
                }
                if let Some(saved) = settings.get(id) {
                    settings.remember(saved.with_default_inputs());
                }
            }
            StudyCommand::ResetStyle(id) => {
                if self.study(id).is_none() {
                    return StudyChange::Unchanged;
                }
                if let Some(saved) = settings.get(id) {
                    settings.remember(saved.with_default_style());
                }
            }
            StudyCommand::ToggleVisibility(id) => {
                if let Some(study) = settings.get(id) {
                    settings.remember(study.with_visibility(!study.visible()));
                }
            }
            StudyCommand::ToggleAllVisibility => {
                let visible = !self.active().all(|s| s.visible());
                for study in &mut settings.configs {
                    if settings.active.contains(&study.id()) {
                        *study = study.with_visibility(visible);
                    }
                }
            }
            StudyCommand::ToggleExpansion => {
                self.legend_expanded = !self.legend_expanded;
                return StudyChange::Visual;
            }
            StudyCommand::Remove(id) => settings.active.retain(|active| *active != id),
            StudyCommand::RemoveAll => settings.active.clear(),
        }
        self.configure(settings, basis)
    }
}

impl StudySettings {
    fn get(&self, id: KlineStudyId) -> Option<KlineStudy> {
        self.configs.iter().find(|study| study.id() == id).copied()
    }

    fn selected(&self) -> impl Iterator<Item = KlineStudy> + '_ {
        self.active.iter().filter_map(|id| self.get(*id))
    }

    fn resolve(&self, basis: Basis) -> Vec<KlineStudy> {
        self.selected()
            .filter_map(|study| study.normalized_for_basis(basis))
            .collect()
    }

    fn remember(&mut self, study: KlineStudy) {
        if let Some(saved) = self
            .configs
            .iter_mut()
            .find(|saved| saved.is_same_type(study))
        {
            *saved = study;
        } else {
            self.configs.push(study);
        }
    }
}

impl StudySnapshot {
    pub(super) fn from_settings(snapshot: &SettingsSnapshot) -> Self {
        let mut settings = StudySettings::default();
        for &study in &snapshot.study_configs {
            if settings.get(study.id()).is_none() {
                settings.configs.push(study);
            }
        }
        let mut selected = Vec::<KlineStudy>::new();
        for study in snapshot
            .active_studies
            .iter()
            .filter_map(|id| settings.get(*id))
        {
            selected.retain(|other| !conflicts_with(*other, study));
            selected.push(study);
        }
        settings.active = selected.iter().map(|s| s.id()).collect();
        Self {
            settings,
            edits: snapshot.tpo_profile_edits.clone(),
        }
    }
}

fn conflicts_with(a: KlineStudy, b: KlineStudy) -> bool {
    a.same_family(b)
        || matches!(
            (a.source_constraint(), b.source_constraint()),
            (
                SourceConstraint::Exclusive(left),
                SourceConstraint::Exclusive(right)
            ) if left != right
        )
}
