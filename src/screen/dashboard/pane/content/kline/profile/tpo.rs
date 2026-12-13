use data::chart::kline::{
    KlineData, KlineStudy, StudyDataSource, TPO_TRADE_COVERAGE_TIMEFRAME, TpoAnchor,
    TpoBoundaryEdits, TpoCalculationError, TpoProfile, TpoProfileSettings, TpoProfileStatus,
    TradeTpoCache, build_tpo_profile_with_source_timeframe,
    build_tpo_profiles_with_source_timeframe,
};
use exchange::unit::price::PriceStep;
use exchange::{Kline, Timeframe, Trade, UnixMs};
use std::collections::BTreeSet;

use super::TpoEditCommand;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum TpoSourceIdentity {
    Kline(Option<(u64, u64)>),
    Trades(Option<data::store::TradeRevision>),
    Tick {
        anchor: Option<data::store::TradeAnchor>,
        data_revision: u64,
        trade_count: usize,
    },
}

impl TpoSourceIdentity {
    pub(super) fn from_trades(data: &KlineData) -> Self {
        match data.base_series() {
            Some(series) if !series.basis().is_time() => Self::Tick {
                anchor: series.tick_session_anchor(),
                data_revision: series.trade_data_revision(),
                trade_count: series.tick_session_count(),
            },
            series => Self::Trades(series.and_then(|s| s.trade_revision())),
        }
    }
}

fn build_compatible(previous: &TpoBuildKey, next: &TpoBuildKey) -> bool {
    previous.ticker == next.ticker
        && previous.source == next.source
        && previous.source_timeframe == next.source_timeframe
        && previous.retained == next.retained
        && previous.settings == next.settings
        && previous.edits == next.edits
}

fn identity_forces_full(previous: &TpoSourceIdentity, next: &TpoSourceIdentity) -> bool {
    match (previous, next) {
        (TpoSourceIdentity::Kline(_), TpoSourceIdentity::Kline(_)) => false,
        (TpoSourceIdentity::Trades(_), TpoSourceIdentity::Trades(_)) => false,
        (
            TpoSourceIdentity::Tick {
                anchor: previous_anchor,
                data_revision: previous_rev,
                trade_count: previous_len,
            },
            TpoSourceIdentity::Tick {
                anchor: next_anchor,
                data_revision: next_rev,
                trade_count: next_len,
            },
        ) => previous_anchor != next_anchor || previous_rev != next_rev || next_len < previous_len,
        _ => true,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TpoBuildKey {
    pub(super) ticker: exchange::TickerInfo,
    pub(super) source: StudyDataSource,
    pub(super) source_timeframe: Timeframe,
    pub(super) settings: TpoProfileSettings,
    pub(super) edits: TpoBoundaryEdits,
    pub(super) retained: Option<(UnixMs, UnixMs)>,
    pub(super) identity: TpoSourceIdentity,
}

#[derive(Default, Clone)]
enum TpoRebuildState {
    #[default]
    Clean,
    Full,
    Profiles(BTreeSet<UnixMs>),
}

pub(super) enum TpoBarScope {
    Retained,
    Session { start: UnixMs, end: UnixMs },
}

enum TpoBuildResult {
    All(Vec<TpoProfile>),
    Dirty(Vec<(usize, TpoProfile)>),
}

#[derive(Default)]
pub(super) struct TpoState {
    profiles: Vec<TpoProfile>,
    edits: TpoBoundaryEdits,
    error: Option<TpoCalculationError>,
    build_key: Option<TpoBuildKey>,
    completed_key: Option<TpoBuildKey>,
    rebuild_state: TpoRebuildState,
    last_rebuild_source: Option<UnixMs>,
    trade_cache: Option<TradeTpoCache>,
}

impl TpoState {
    pub fn invalidate(&mut self) {
        self.rebuild_state = TpoRebuildState::Full;
        self.last_rebuild_source = None;
    }

    pub(super) fn clear_source(&mut self) -> bool {
        let changed = !self.profiles.is_empty() || self.error.is_some();
        self.profiles.clear();
        self.error = None;
        self.build_key = None;
        self.completed_key = None;
        self.rebuild_state = TpoRebuildState::Clean;
        self.last_rebuild_source = None;
        self.trade_cache = None;
        changed
    }

    pub fn rebuild(
        &mut self,
        study: Option<KlineStudy>,
        load_bars: impl Fn(TpoBarScope) -> Vec<Kline>,
        price_step: PriceStep,
        source_timeframe: Timeframe,
        now: UnixMs,
        ticker: exchange::TickerInfo,
        retained: Option<(UnixMs, UnixMs)>,
        identity: TpoSourceIdentity,
    ) -> bool {
        let Some(KlineStudy::TpoProfile {
            source: StudyDataSource::Kline,
            anchor,
            letter_period,
            value_area_percent,
            ..
        }) = study
        else {
            return self.clear_source();
        };

        self.trade_cache = None;
        let settings = TpoProfileSettings {
            anchor,
            letter_period,
            price_step,
            value_area_percent,
        };
        let key = TpoBuildKey {
            ticker,
            source: StudyDataSource::Kline,
            source_timeframe,
            settings,
            edits: self.edits.clone(),
            retained,
            identity,
        };
        self.prepare_rebuild(&key, now);
        let Some(rebuild_state) = self.take_rebuild_state() else {
            return false;
        };
        let result = match rebuild_state {
            TpoRebuildState::Full => self
                .rebuild_all_profiles(
                    &load_bars(TpoBarScope::Retained),
                    settings,
                    source_timeframe,
                    now,
                )
                .map(TpoBuildResult::All),
            TpoRebuildState::Profiles(dirty) => {
                match self.rebuild_dirty_profiles(
                    &load_bars,
                    &dirty,
                    settings,
                    source_timeframe,
                    now,
                ) {
                    Some(result) => result,
                    None => self
                        .rebuild_all_profiles(
                            &load_bars(TpoBarScope::Retained),
                            settings,
                            source_timeframe,
                            now,
                        )
                        .map(TpoBuildResult::All),
                }
            }
            TpoRebuildState::Clean => unreachable!(),
        };

        self.apply_result(key, result, now)
    }

    pub(super) fn rebuild_trades(
        &mut self,
        store: &data::TickerStore,
        study: Option<KlineStudy>,
        data: &KlineData,
        now: UnixMs,
        coverage: impl Fn(UnixMs, UnixMs) -> TpoProfileStatus,
    ) -> bool {
        let Some(KlineStudy::TpoProfile {
            source: StudyDataSource::Trades,
            anchor,
            letter_period,
            value_area_percent,
            ..
        }) = study
        else {
            return self.clear_source();
        };

        let ticker = data.base_ticker();
        let identity = TpoSourceIdentity::from_trades(data);
        let price_step = data.tick_size();
        let settings = TpoProfileSettings {
            anchor,
            letter_period,
            price_step,
            value_area_percent,
        };
        let key = TpoBuildKey {
            ticker,
            source: StudyDataSource::Trades,
            source_timeframe: TPO_TRADE_COVERAGE_TIMEFRAME,
            settings,
            edits: self.edits.clone(),
            retained: None,
            identity: identity.clone(),
        };
        self.prepare_rebuild(&key, now);
        if self
            .trade_cache
            .as_ref()
            .is_some_and(|cache| !cache.matches_source(settings, &self.edits))
        {
            self.trade_cache = None;
        }
        let cache_synced = match &identity {
            TpoSourceIdentity::Trades(Some(expected)) => {
                let previous = self.build_key.as_ref().and_then(|key| match key.identity {
                    TpoSourceIdentity::Trades(rev) if key.ticker == ticker => rev,
                    _ => None,
                });
                let (revision, change) = store.trade_changes_since(ticker, previous);
                if revision != *expected {
                    return false;
                }
                match change {
                    data::store::TradeChange::Rebuild => false,
                    data::store::TradeChange::Unchanged => self.trade_cache.is_some(),
                    data::store::TradeChange::Appended(rows) => {
                        self.mark_live_trades_dirty(&rows);
                        self.trade_cache.as_mut().is_some_and(|cache| {
                            cache.append(&rows);
                            true
                        })
                    }
                }
            }
            TpoSourceIdentity::Tick { trade_count, .. } => self
                .trade_cache
                .as_ref()
                .is_some_and(|cache| cache.trade_count() == *trade_count),
            TpoSourceIdentity::Trades(None) | TpoSourceIdentity::Kline(_) => false,
        };
        if !cache_synced {
            let mut cache = match TradeTpoCache::empty(settings, self.edits.clone()) {
                Ok(cache) => cache,
                Err(error) => return self.apply_result(key, Err(error), now),
            };
            match identity {
                TpoSourceIdentity::Tick {
                    anchor: Some(anchor),
                    ..
                } => {
                    store.for_each_trade_slice_from(ticker, anchor, |slice| {
                        cache.append(slice);
                    });
                }
                _ => {
                    store.for_each_trade_slice(ticker, |slice| {
                        cache.append(slice);
                    });
                }
            }
            self.trade_cache = Some(cache);
            self.rebuild_state = TpoRebuildState::Full;
        }

        let Some(rebuild_state) = self.take_rebuild_state() else {
            return false;
        };
        let cache = self
            .trade_cache
            .as_ref()
            .expect("trade TPO cache initialized before rebuilding");
        let result = match rebuild_state {
            TpoRebuildState::Clean => unreachable!(),
            TpoRebuildState::Full => cache
                .build_profiles(settings, now, &coverage)
                .map(TpoBuildResult::All),
            TpoRebuildState::Profiles(dirty) => {
                match self.rebuild_dirty_trade_profiles(cache, &dirty, settings, now, &coverage) {
                    Some(result) => result,
                    None => cache
                        .build_profiles(settings, now, &coverage)
                        .map(TpoBuildResult::All),
                }
            }
        };
        self.apply_result(key, result, now)
    }

    fn prepare_rebuild(&mut self, key: &TpoBuildKey, now: UnixMs) {
        self.mark_active_profile_dirty(now, key.source_timeframe);
        let previous = self.build_key.as_ref();
        let source_changed = previous.is_none_or(|old| {
            old.ticker != key.ticker || identity_forces_full(&old.identity, &key.identity)
        });
        if source_changed {
            self.trade_cache = None;
        }
        if source_changed || previous.is_some_and(|old| !build_compatible(old, key)) {
            self.rebuild_state = TpoRebuildState::Full;
        }
    }

    fn take_rebuild_state(&mut self) -> Option<TpoRebuildState> {
        match std::mem::take(&mut self.rebuild_state) {
            TpoRebuildState::Clean => None,
            state => Some(state),
        }
    }

    fn apply_result(
        &mut self,
        key: TpoBuildKey,
        result: Result<TpoBuildResult, TpoCalculationError>,
        now: UnixMs,
    ) -> bool {
        let source_timeframe = key.source_timeframe;
        self.completed_key = Some(key.clone());
        self.build_key = Some(key);
        self.last_rebuild_source = Some(now.floor_to(source_timeframe));
        let changed = match result {
            Ok(TpoBuildResult::All(profiles)) => {
                let changed = self.profiles != profiles || self.error.is_some();
                if changed {
                    self.profiles = profiles;
                }
                self.error = None;
                changed
            }
            Ok(TpoBuildResult::Dirty(replacements)) => {
                let mut changed = self.error.is_some();
                for (index, profile) in replacements {
                    if self.profiles[index] != profile {
                        self.profiles[index] = profile;
                        changed = true;
                    }
                }
                self.error = None;
                changed
            }
            Err(error) => {
                let changed = !self.profiles.is_empty() || self.error != Some(error);
                self.profiles.clear();
                self.error = Some(error);
                changed
            }
        };
        self.rebuild_state = TpoRebuildState::Clean;
        changed
    }

    fn rebuild_all_profiles(
        &self,
        bars: &[Kline],
        settings: TpoProfileSettings,
        source_timeframe: Timeframe,
        now: UnixMs,
    ) -> Result<Vec<TpoProfile>, TpoCalculationError> {
        build_tpo_profiles_with_source_timeframe(
            bars,
            settings,
            self.edits.clone(),
            source_timeframe,
            now,
        )
    }

    fn rebuild_dirty_profiles(
        &self,
        load_bars: &impl Fn(TpoBarScope) -> Vec<Kline>,
        dirty: &BTreeSet<UnixMs>,
        settings: TpoProfileSettings,
        source_timeframe: Timeframe,
        now: UnixMs,
    ) -> Option<Result<TpoBuildResult, TpoCalculationError>> {
        let mut replacements = Vec::with_capacity(dirty.len());
        for start in dirty {
            let index = self
                .profiles
                .binary_search_by_key(start, |profile| profile.start)
                .ok()?;
            let end = self.profiles[index].end;
            let bars = load_bars(TpoBarScope::Session { start: *start, end });
            let profile = match build_tpo_profile_with_source_timeframe(
                &bars,
                *start,
                end,
                settings,
                source_timeframe,
                now,
            ) {
                Ok(profile) => profile,
                Err(error) => return Some(Err(error)),
            };
            replacements.push((index, profile));
        }
        Some(Ok(TpoBuildResult::Dirty(replacements)))
    }

    fn rebuild_dirty_trade_profiles(
        &self,
        cache: &TradeTpoCache,
        dirty: &BTreeSet<UnixMs>,
        settings: TpoProfileSettings,
        now: UnixMs,
        coverage: &impl Fn(UnixMs, UnixMs) -> TpoProfileStatus,
    ) -> Option<Result<TpoBuildResult, TpoCalculationError>> {
        let mut replacements = Vec::with_capacity(dirty.len());
        for start in dirty {
            let index = self
                .profiles
                .binary_search_by_key(start, |profile| profile.start)
                .ok()?;
            let end = self.profiles[index].end;
            let profile = match cache.build_profile(*start, settings, now, coverage(*start, end))? {
                Ok(profile) => profile,
                Err(error) => return Some(Err(error)),
            };
            replacements.push((index, profile));
        }
        Some(Ok(TpoBuildResult::Dirty(replacements)))
    }

    fn uses_source(&self, source: StudyDataSource, source_timeframe: Timeframe) -> bool {
        self.build_key
            .as_ref()
            .is_some_and(|key| key.source == source && key.source_timeframe == source_timeframe)
    }

    pub(super) fn mark_live_trades_dirty(&mut self, trades: &[Trade]) {
        if self.uses_source(StudyDataSource::Trades, TPO_TRADE_COVERAGE_TIMEFRAME) {
            self.mark_times_dirty(trades.iter().map(|trade| trade.time));
        }
    }

    fn mark_times_dirty(&mut self, times: impl IntoIterator<Item = UnixMs>) {
        if matches!(self.rebuild_state, TpoRebuildState::Full) {
            return;
        }

        let mut dirty = BTreeSet::new();
        for time in times {
            let Some(profile_start) = self.profile_start_for(time) else {
                self.rebuild_state = TpoRebuildState::Full;
                return;
            };
            dirty.insert(profile_start);
        }
        for profile_start in dirty {
            self.mark_profile_dirty(profile_start);
        }
    }

    fn profile_start_for(&self, time: UnixMs) -> Option<UnixMs> {
        let index = self
            .profiles
            .partition_point(|profile| profile.start <= time);
        index.checked_sub(1).and_then(|index| {
            let profile = &self.profiles[index];
            (time < profile.end).then_some(profile.start)
        })
    }

    fn mark_profile_dirty(&mut self, start: UnixMs) {
        if matches!(self.rebuild_state, TpoRebuildState::Full) {
            return;
        }
        if let TpoRebuildState::Profiles(dirty) = &mut self.rebuild_state {
            dirty.insert(start);
            return;
        }
        let mut dirty = BTreeSet::new();
        dirty.insert(start);
        self.rebuild_state = TpoRebuildState::Profiles(dirty);
    }

    fn mark_active_profile_dirty(&mut self, now: UnixMs, source_timeframe: Timeframe) {
        let source_time = now.floor_to(source_timeframe);
        if self.last_rebuild_source == Some(source_time) {
            return;
        }
        self.last_rebuild_source = Some(source_time);
        let active_profile = self
            .profiles
            .iter()
            .find(|profile| {
                profile.start <= source_time
                    && source_time < profile.end
                    && profile.status != data::chart::kline::TpoProfileStatus::Complete
            })
            .map(|profile| profile.start);
        if let Some(start) = active_profile {
            self.mark_profile_dirty(start);
        }
    }

    pub fn profiles(&self) -> &[TpoProfile] {
        &self.profiles
    }

    /// Ready only when the completed build matches `key` and no session is
    /// dirty. A dirty session keeps the previous profiles pending until
    /// its replacement is installed.
    pub(super) fn ready_for(&self, key: &TpoBuildKey) -> bool {
        self.error.is_none()
            && matches!(self.rebuild_state, TpoRebuildState::Clean)
            && self.completed_key.as_ref() == Some(key)
    }

    /// A proved write outside the retained range does not change the
    /// completed profiles; carry the source version forward so the build
    /// stays ready.
    pub fn edits(&self) -> &TpoBoundaryEdits {
        &self.edits
    }

    pub(super) fn profile_ranges_overlapping(
        &self,
        start: UnixMs,
        end: UnixMs,
        anchor: TpoAnchor,
    ) -> Vec<(UnixMs, UnixMs)> {
        self.edits.profile_ranges_overlapping(start, end, anchor)
    }

    pub(super) fn restore_edits(&mut self, edits: TpoBoundaryEdits) {
        self.edits = edits;
    }

    pub(super) fn apply_edit(&mut self, edit: TpoEditCommand, anchor: TpoAnchor) {
        match edit {
            TpoEditCommand::SplitAt(boundary) => self.edits.split_at(boundary),
            TpoEditCommand::MergeAt(boundary) => self.edits.merge_at(boundary),
            TpoEditCommand::MoveBoundary { from, to } => {
                if from != to {
                    self.edits.move_boundary(from, to, anchor);
                }
            }
            TpoEditCommand::Reset { start, end } => self.edits.clear_range(start, end, anchor),
        }
    }
}
