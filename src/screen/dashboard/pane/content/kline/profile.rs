mod source;
mod tpo;

use data::chart::Basis;
use data::chart::kline::{
    KlineData, RecurringKlineProfileIndex, StudyDataSource, VolumeProfileSchedule,
};
use data::chart::kline::{KlineStudy, TpoAnchor, TpoBoundaryEdits, TpoProfile, TpoProfileStatus};
use exchange::adapter::Exchange;
use exchange::unit::price::PriceStep;
use exchange::{TickerInfo, Timeframe, Trade, UnixMs};
use std::collections::{BTreeMap, BTreeSet};

use self::source::ProfileKlineSource;
use self::tpo::{TpoBarScope, TpoBuildKey, TpoSourceIdentity, TpoState};

fn profile_source_timeframe(chart_timeframe: Timeframe, exchange: Exchange) -> Timeframe {
    let preferred = if chart_timeframe <= Timeframe::H2 {
        Timeframe::M1
    } else if chart_timeframe <= Timeframe::H4 {
        Timeframe::M3
    } else if chart_timeframe <= Timeframe::H12 {
        Timeframe::M5
    } else {
        Timeframe::M15
    };
    Timeframe::KLINE
        .into_iter()
        .find(|timeframe| *timeframe >= preferred && exchange.supports_kline_timeframe(*timeframe))
        .expect("all exchanges support a coarser profile source timeframe")
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ProfilePlan {
    pub(super) kline_source_timeframe: Option<Timeframe>,
    kline_volume_profiles: Vec<VolumeProfileSchedule>,
    pub(super) tpo_study: Option<KlineStudy>,
    pub(super) recurring_trade_profiles: Vec<(Timeframe, PriceStep)>,
}

impl ProfilePlan {
    pub(super) fn new(
        basis: Basis,
        active_studies: impl Iterator<Item = KlineStudy> + Clone,
        data: &KlineData,
    ) -> Self {
        let time_basis = basis.is_time();

        let mut tpo_study = None;
        let mut kline_volume_profiles = Vec::new();
        let mut has_kline_source = false;
        for study in active_studies.clone() {
            if time_basis && tpo_study.is_none() && study.is_tpo_profile() {
                tpo_study = Some(study);
            }
            if time_basis && study.source() == StudyDataSource::Kline {
                has_kline_source = true;
                if let Some(schedule) = study.volume_profile_schedule() {
                    kline_volume_profiles.push(schedule);
                }
            }
        }

        ProfilePlan {
            kline_source_timeframe: has_kline_source.then(|| match basis {
                Basis::Time(timeframe) => {
                    profile_source_timeframe(timeframe, data.base_ticker().exchange())
                }
                Basis::Tick(_) => Timeframe::M1,
            }),
            kline_volume_profiles,
            tpo_study,
            recurring_trade_profiles: data
                .recurring_profile_cache_requirements(active_studies, basis),
        }
    }

    pub(super) fn uses_external_kline_source(&self, basis: data::chart::Basis) -> bool {
        matches!(
            (self.kline_source_timeframe, basis),
            (Some(source), data::chart::Basis::Time(chart)) if source != chart
        )
    }

    fn fetch_windows(
        &self,
        visible_window: (UnixMs, UnixMs),
        tpo_ranges: &[(UnixMs, UnixMs)],
    ) -> Vec<(UnixMs, UnixMs)> {
        let mut windows = Vec::new();
        for schedule in &self.kline_volume_profiles {
            match schedule {
                VolumeProfileSchedule::VisibleRange => windows.push(visible_window),
                VolumeProfileSchedule::Recurring { interval } => {
                    let mut start = visible_window.0.floor_to(*interval);
                    let end = visible_window
                        .1
                        .saturating_sub(1)
                        .floor_to(*interval)
                        .offset_by_timeframe(*interval, 1);
                    while start < end {
                        let next = start.offset_by_timeframe(*interval, 1);
                        if next <= start {
                            break;
                        }
                        windows.push((start, next));
                        start = next;
                    }
                }
            }
        }
        windows.extend_from_slice(tpo_ranges);
        windows.retain(|(start, end)| start < end);
        windows.sort_unstable();

        let mut merged: Vec<(UnixMs, UnixMs)> = Vec::new();
        for (start, end) in windows {
            if let Some((_, previous_end)) = merged.last_mut()
                && start <= *previous_end
            {
                *previous_end = (*previous_end).max(end);
            } else {
                merged.push((start, end));
            }
        }
        merged
    }
}

#[derive(Debug, Clone, Copy)]
pub enum TpoEditCommand {
    SplitAt(UnixMs),
    MergeAt(UnixMs),
    MoveBoundary { from: UnixMs, to: UnixMs },
    Reset { start: UnixMs, end: UnixMs },
}

#[derive(Default)]
pub(super) struct ProfileState {
    source: ProfileKlineSource,
    tpo: TpoState,
    recurring_source: Option<RecurringProfileSource>,
    recurring: BTreeMap<Timeframe, RecurringKlineProfileIndex>,
}

#[derive(Clone, Copy, PartialEq)]
struct RecurringProfileSource {
    ticker: TickerInfo,
    basis: Basis,
    timeframe: Timeframe,
    price_step: PriceStep,
}

impl ProfileState {
    /// The single candle-backed study reconciliation entry point. Any
    /// applied-version change rebuilds profiles from the retained range.
    pub(super) fn reconcile_kline_profiles(
        &mut self,
        plan: &ProfilePlan,
        basis: Basis,
        data: &KlineData,
        ticker_store: &data::TickerStore,
    ) -> bool {
        let Some(timeframe) = plan.kline_source_timeframe else {
            return false;
        };
        let ticker = data.base_ticker();
        if self.source.retained(timeframe).is_none() {
            return false;
        }
        let version = ticker_store.kline_version(ticker, timeframe);
        let applied = self.source.applied_version();
        if applied == Some((ticker, version)) {
            return false;
        }
        self.source
            .advance_to(ticker, ticker_store.candles(ticker, timeframe));
        self.clear_recurring_profiles();
        self.configure_recurring_profiles(plan, basis, data);
        if plan
            .tpo_study
            .is_some_and(|study| study.source() == StudyDataSource::Kline)
        {
            self.tpo.invalidate();
        }
        true
    }

    pub(super) fn configure_recurring_profiles(
        &mut self,
        plan: &ProfilePlan,
        basis: Basis,
        data: &KlineData,
    ) {
        let intervals = plan
            .kline_volume_profiles
            .iter()
            .filter_map(|schedule| match schedule {
                VolumeProfileSchedule::Recurring { interval } => Some(*interval),
                VolumeProfileSchedule::VisibleRange => None,
            })
            .collect::<BTreeSet<_>>();
        let source = plan
            .kline_source_timeframe
            .map(|timeframe| RecurringProfileSource {
                ticker: data.base_ticker(),
                basis,
                timeframe,
                price_step: data.tick_size(),
            });
        if intervals.is_empty() || source != self.recurring_source {
            self.clear_recurring_profiles();
        }
        self.recurring_source = source.filter(|_| !intervals.is_empty());
        self.recurring
            .retain(|interval, _| intervals.contains(interval));
        let Some(source) = self.recurring_source else {
            return;
        };
        let missing = intervals
            .into_iter()
            .filter(|interval| !self.recurring.contains_key(interval))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return;
        }
        let Some(bars) = self.source.bars() else {
            return;
        };
        let Some((start, end)) = self.source.retained(source.timeframe) else {
            return;
        };
        let bars = bars.range(start, end).collect::<Vec<_>>();
        for interval in missing {
            let mut index = RecurringKlineProfileIndex::new(interval, source.price_step);
            index.upsert_bars(&bars);
            self.recurring.insert(interval, index);
        }
    }

    pub(super) fn recurring_profiles(&self) -> &BTreeMap<Timeframe, RecurringKlineProfileIndex> {
        &self.recurring
    }

    pub(super) fn clear_recurring_profiles(&mut self) {
        self.recurring.clear();
        self.recurring_source = None;
    }

    pub(super) fn kline_fetch_windows(
        &self,
        plan: &ProfilePlan,
        visible_window: Option<(UnixMs, UnixMs)>,
        now: UnixMs,
    ) -> Vec<(UnixMs, UnixMs)> {
        let anchor = plan
            .tpo_study
            .filter(|study| study.source() == StudyDataSource::Kline)
            .and_then(|study| study.tpo_anchor())
            .unwrap_or_default();
        let fallback_start = anchor.floor(now);
        let visible_window =
            visible_window.unwrap_or_else(|| (fallback_start, anchor.offset(fallback_start, 1)));
        let tpo_ranges = if plan
            .tpo_study
            .is_some_and(|study| study.source() == StudyDataSource::Kline)
        {
            self.profile_ranges_overlapping(visible_window.0, visible_window.1, anchor)
        } else {
            Vec::new()
        };
        plan.fetch_windows(visible_window, &tpo_ranges)
    }

    pub(super) fn apply_edit(&mut self, edit: TpoEditCommand, anchor: TpoAnchor) {
        self.tpo.apply_edit(edit, anchor);
    }

    pub(super) fn bars(&self) -> Option<&data::store::Candles> {
        self.source.bars()
    }
    pub(super) fn profile_source_range(&self, timeframe: Timeframe) -> Option<(UnixMs, UnixMs)> {
        self.source.retained(timeframe)
    }

    pub(super) fn source_revision(&self) -> u64 {
        self.source.revision()
    }

    pub(super) fn configure_source_retention(
        &mut self,
        windows: &[(UnixMs, UnixMs)],
        visible_span: u64,
        now: UnixMs,
        timeframe: Timeframe,
    ) {
        let start = now.floor_to(Timeframe::D1);
        let fallback = (start, start.offset_by_timeframe(Timeframe::D1, 1));
        let windows = if windows.is_empty() {
            std::slice::from_ref(&fallback)
        } else {
            windows
        };
        self.source
            .configure_retention(windows, visible_span, timeframe);
    }

    pub(super) fn clear_kline_source(&mut self) {
        self.source.clear();
        self.clear_recurring_profiles();
    }

    pub(super) fn rebuild_tpo_from_klines(
        &mut self,
        study: Option<KlineStudy>,
        ticker: TickerInfo,
        price_step: PriceStep,
        source_timeframe: Timeframe,
        now: UnixMs,
    ) -> bool {
        let retained = self.source.retained(source_timeframe);
        let identity = TpoSourceIdentity::Kline(self.source.applied_version().and_then(|(_, v)| v));
        let source = &self.source;
        self.tpo.rebuild(
            study,
            |scope| {
                let Some((retained_start, retained_end)) = source.retained(source_timeframe) else {
                    return Vec::new();
                };
                let (start, end) = match scope {
                    TpoBarScope::Retained => (retained_start, retained_end),
                    TpoBarScope::Session { start, end } => {
                        (start.max(retained_start), end.min(retained_end))
                    }
                };
                source
                    .bars()
                    .map_or_else(Vec::new, |bars| bars.range(start, end).collect())
            },
            price_step,
            source_timeframe,
            now,
            ticker,
            retained,
            identity,
        )
    }

    pub(super) fn rebuild_tpo_from_trades(
        &mut self,
        store: Option<&data::TickerStore>,
        study: Option<KlineStudy>,
        trades: &[Trade],
        trade_sequence_id: Option<uuid::Uuid>,
        price_step: PriceStep,
        now: UnixMs,
        ticker: TickerInfo,
        trade_revision: Option<data::store::TradeRevision>,
        tick_identity: Option<(uuid::Uuid, usize)>,
        coverage: impl Fn(UnixMs, UnixMs) -> TpoProfileStatus,
    ) -> bool {
        let identity = Self::trade_identity(trade_revision, tick_identity);
        self.tpo.rebuild_trades(
            store,
            study,
            trades,
            trade_sequence_id,
            price_step,
            now,
            ticker,
            identity,
            coverage,
        )
    }

    fn trade_identity(
        trade_revision: Option<data::store::TradeRevision>,
        tick_identity: Option<(uuid::Uuid, usize)>,
    ) -> TpoSourceIdentity {
        match (trade_revision, tick_identity) {
            (Some(revision), _) => TpoSourceIdentity::Trades(revision),
            (None, Some((sequence_id, log_len))) => TpoSourceIdentity::Tick {
                sequence_id,
                log_len,
            },
            (None, None) => TpoSourceIdentity::Kline(None),
        }
    }

    /// The build key the completed TPO profiles must match to publish:
    /// ticker, source and retained identity, settings, and boundary edits.
    fn tpo_expected_key(
        &self,
        study: &KlineStudy,
        data: &KlineData,
        trade_revision: Option<data::store::TradeRevision>,
        tick_identity: Option<(uuid::Uuid, usize)>,
    ) -> Option<TpoBuildKey> {
        let KlineStudy::TpoProfile {
            source,
            anchor,
            letter_period,
            value_area_percent,
            ..
        } = study
        else {
            return None;
        };
        let ticker = data.base_ticker();
        let (source_timeframe, retained, identity) = match source {
            StudyDataSource::Kline => {
                let timeframe = self.source.timeframe()?;
                (
                    timeframe,
                    self.source.retained(timeframe),
                    TpoSourceIdentity::Kline(self.source.applied_version()?.1),
                )
            }
            StudyDataSource::Trades => (
                data::chart::kline::TPO_TRADE_COVERAGE_TIMEFRAME,
                None,
                Self::trade_identity(trade_revision, tick_identity),
            ),
        };
        Some(TpoBuildKey {
            ticker,
            source: *source,
            source_timeframe,
            settings: data::chart::kline::TpoProfileSettings {
                anchor: *anchor,
                letter_period: *letter_period,
                price_step: data.tick_size(),
                value_area_percent: *value_area_percent,
            },
            edits: self.tpo.edits().clone(),
            retained,
            identity,
        })
    }

    pub(super) fn tpo_ready_view(
        &self,
        study: &KlineStudy,
        data: &KlineData,
        trade_revision: Option<data::store::TradeRevision>,
        tick_identity: Option<(uuid::Uuid, usize)>,
    ) -> Option<(&[TpoProfile], &TpoBoundaryEdits)> {
        let key = self.tpo_expected_key(study, data, trade_revision, tick_identity)?;
        self.tpo
            .ready_for(&key)
            .then(|| (self.tpo.profiles(), self.tpo.edits()))
    }

    pub(super) fn tpo_is_ready(
        &self,
        study: &KlineStudy,
        data: &KlineData,
        trade_revision: Option<data::store::TradeRevision>,
        tick_identity: Option<(uuid::Uuid, usize)>,
    ) -> bool {
        self.tpo_ready_view(study, data, trade_revision, tick_identity)
            .is_some()
    }

    pub(super) fn clear_tpo_source(&mut self) -> bool {
        self.tpo.clear_source()
    }

    pub(super) fn apply_trade_update(&mut self, trades: &[Trade]) {
        self.tpo.mark_live_trades_dirty(trades);
    }

    pub(super) fn invalidate_tpo(&mut self) {
        self.tpo.invalidate();
    }

    pub(super) fn edits(&self) -> &TpoBoundaryEdits {
        self.tpo.edits()
    }

    pub(super) fn profile_ranges_overlapping(
        &self,
        start: UnixMs,
        end: UnixMs,
        anchor: TpoAnchor,
    ) -> Vec<(UnixMs, UnixMs)> {
        self.tpo.profile_ranges_overlapping(start, end, anchor)
    }

    pub(super) fn restore_edits(&mut self, edits: TpoBoundaryEdits) {
        self.tpo.restore_edits(edits);
    }
}
