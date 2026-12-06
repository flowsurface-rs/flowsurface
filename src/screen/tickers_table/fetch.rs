use super::{Message, MetadataSource};
use data::{InternalError, MarketMetadata};
use exchange::{
    Ticker, TickerInfo,
    adapter::{AdapterHandles, MarketKind, Venue},
};
use iced::Task;
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// How often to refresh stats while the ticker table is visible (seconds).
pub(super) const ACTIVE_UPDATE_INTERVAL: u64 = 13;

/// How often to refresh stats while the ticker table is hidden (seconds).
pub(super) const INACTIVE_UPDATE_INTERVAL: u64 = 300;

/// Wait this long after exchange toggles before firing one merged stats fetch (milliseconds).
const EXCHANGE_TOGGLE_DEBOUNCE_MS: u64 = 1_000;

/// Internal tick for debounce checks and loading-dot animation updates (milliseconds).
pub(super) const EXCHANGE_TOGGLE_DEBOUNCE_TICK_MS: u64 = 200;

pub(super) fn available_markets(venue: Venue) -> &'static [MarketKind] {
    match venue {
        Venue::Binance | Venue::Bybit | Venue::Okex => &MarketKind::ALL,
        Venue::Hyperliquid => &[MarketKind::Spot, MarketKind::LinearPerps],
        // Skip metadata fetch for Mexc spot as it requires protobuf for websocket
        // TODO: include after protobuf implementation and Mexc spot markets ready to stream
        Venue::Mexc => &[MarketKind::LinearPerps, MarketKind::InversePerps],
    }
}

#[derive(Debug)]
enum DebounceState {
    Idle,
    Waiting { deadline: Instant },
}

#[derive(Debug, Default)]
struct LoadingDots {
    phase: u8,
}

impl LoadingDots {
    fn tick(&mut self, active: bool) {
        if !active {
            self.phase = 0;
            return;
        }

        self.phase = (self.phase + 1) % 3;
    }

    fn dots(&self) -> &'static str {
        match self.phase {
            0 => ".",
            1 => "..",
            _ => "...",
        }
    }
}

pub(super) enum VenueStatus {
    Loading(&'static str),
    Unavailable { retrying: Option<&'static str> },
    Ready,
}

pub(super) struct VenueFeeds {
    handles: AdapterHandles,
    metadata: MarketMetadata,
    stats: StatsFetchState,
    unavailable: FxHashSet<Venue>,
    loading: LoadingDots,
}

impl VenueFeeds {
    pub(super) fn new(handles: AdapterHandles, metadata: MarketMetadata) -> Self {
        Self {
            handles,
            metadata,
            stats: StatsFetchState::default(),
            unavailable: FxHashSet::default(),
            loading: LoadingDots::default(),
        }
    }

    pub(super) fn metadata(&self) -> &MarketMetadata {
        &self.metadata
    }

    pub(super) fn metadata_mut(&mut self) -> &mut MarketMetadata {
        &mut self.metadata
    }

    pub(super) fn is_available(&self, venue: Venue) -> bool {
        !self.unavailable.contains(&venue)
    }

    pub(super) fn venue_status(&self, venue: Venue) -> VenueStatus {
        if self.unavailable.contains(&venue) {
            VenueStatus::Unavailable {
                retrying: self
                    .metadata
                    .is_in_flight(venue)
                    .then(|| self.loading.dots()),
            }
        } else if self.metadata.is_in_flight(venue) || self.stats.is_in_flight(venue) {
            VenueStatus::Loading(self.loading.dots())
        } else {
            VenueStatus::Ready
        }
    }

    pub(super) fn start_metadata_fetches(
        &mut self,
        venues: impl IntoIterator<Item = Venue>,
    ) -> Vec<Task<Message>> {
        venues
            .into_iter()
            .map(|venue| {
                self.metadata.begin_fetch(venue);
                fetch_metadata_task_with_cache(&self.handles, &self.metadata, venue)
            })
            .collect()
    }

    pub(super) fn fetch_metadata_if_needed(&mut self, venue: Venue) -> Option<Task<Message>> {
        if self.metadata.needs_fetch(venue) {
            self.metadata
                .begin_fetch(venue)
                .then(|| fetch_metadata_task_with_cache(&self.handles, &self.metadata, venue))
        } else {
            self.stats.on_exchange_enabled(venue, Instant::now());
            None
        }
    }

    pub(super) fn force_refresh(&mut self, venues: &FxHashSet<Venue>) -> Option<Task<Message>> {
        let tasks = venues
            .iter()
            .copied()
            .filter(|venue| self.metadata.begin_fetch(*venue))
            .map(|venue| fetch_metadata_task(&self.handles, venue))
            .collect::<Vec<_>>();

        (!tasks.is_empty()).then(|| Task::batch(tasks))
    }

    pub(super) fn retry(&mut self, venue: Venue) -> Option<Task<Message>> {
        if self.unavailable.contains(&venue) && self.metadata.begin_fetch(venue) {
            Some(fetch_metadata_task(&self.handles, venue))
        } else {
            None
        }
    }

    pub(super) fn ingest_metadata(
        &mut self,
        venue: Venue,
        info: &HashMap<Ticker, Option<TickerInfo>>,
        source: MetadataSource,
    ) {
        self.metadata.ingest(venue, info, source);

        if !matches!(
            source,
            MetadataSource::Cached {
                refresh_pending: true,
                ..
            }
        ) {
            self.metadata.complete_fetch(venue);
            self.unavailable.remove(&venue);
            self.reset_loading_if_idle();
        }
    }

    pub(super) fn metadata_failed(&mut self, venue: Venue, err: &InternalError) -> bool {
        self.metadata.complete_fetch(venue);
        self.reset_loading_if_idle();

        if self.metadata.usable_entries_for(venue).is_empty() {
            self.unavailable.insert(venue);
            self.stats.on_exchange_disabled(venue);
            return true;
        }

        log::warn!(
            "Ticker metadata refresh failed for {venue:?}, continuing with cached data: {err}"
        );
        false
    }

    pub(super) fn exchange_disabled(&mut self, venue: Venue) {
        self.stats.on_exchange_disabled(venue);
    }

    pub(super) fn stats_task(&mut self, venues: FxHashSet<Venue>) -> Option<Task<Message>> {
        if venues.is_empty() {
            return None;
        }

        let now = Instant::now();
        let min_interval = Duration::from_secs(ACTIVE_UPDATE_INTERVAL);
        let scheduled = self.stats.schedule_venues(venues, now, min_interval);

        if scheduled.is_empty() {
            return None;
        }

        let fetch_tasks = scheduled
            .into_iter()
            .map(|venue| fetch_ticker_stats_task(&self.handles, venue, self.metadata.tickers()))
            .collect::<Vec<_>>();

        Some(Task::batch(fetch_tasks))
    }

    pub(super) fn complete_stats(&mut self, venue: Venue) -> bool {
        let done = self.stats.complete_venue(venue);
        self.reset_loading_if_idle();
        done
    }

    pub(super) fn needs_tick(&self) -> bool {
        self.metadata.any_in_flight()
            || self.stats.any_in_flight()
            || self.stats.has_pending_debounce()
    }

    fn reset_loading_if_idle(&mut self) {
        if !self.metadata.any_in_flight() && !self.stats.any_in_flight() {
            self.loading.phase = 0;
        }
    }

    pub(super) fn tick_loading(&mut self) {
        self.loading
            .tick(self.metadata.any_in_flight() || self.stats.any_in_flight());
    }

    pub(super) fn debounce_ready_take(&mut self) -> bool {
        if !self.stats.debounce_is_ready(Instant::now()) {
            return false;
        }

        self.stats.clear_debounce();
        true
    }
}

#[derive(Debug, Default)]
struct VenueStatsFetch {
    in_flight: bool,
    last_started_at: Option<Instant>,
    force_refresh: bool,
}

/// Keeps ticker-stats fetch behavior predictable and spam-safe.
#[derive(Debug)]
struct StatsFetchState {
    debounce: DebounceState,
    venues: FxHashMap<Venue, VenueStatsFetch>,
}

impl Default for StatsFetchState {
    fn default() -> Self {
        Self {
            debounce: DebounceState::Idle,
            venues: FxHashMap::default(),
        }
    }
}

impl StatsFetchState {
    fn on_exchange_enabled(&mut self, venue: Venue, now: Instant) {
        let entry = self.venues.entry(venue).or_default();
        if entry.last_started_at.is_none() {
            entry.force_refresh = true;
        }

        self.debounce = DebounceState::Waiting {
            deadline: now + Duration::from_millis(EXCHANGE_TOGGLE_DEBOUNCE_MS),
        };
    }

    fn on_exchange_disabled(&mut self, venue: Venue) {
        if let Some(entry) = self.venues.get_mut(&venue) {
            entry.force_refresh = false;
        }
    }

    fn debounce_is_ready(&self, now: Instant) -> bool {
        matches!(self.debounce, DebounceState::Waiting { deadline } if now >= deadline)
    }

    fn has_pending_debounce(&self) -> bool {
        matches!(self.debounce, DebounceState::Waiting { .. })
    }

    fn clear_debounce(&mut self) {
        self.debounce = DebounceState::Idle;
    }

    fn schedule_venues(
        &mut self,
        venues: FxHashSet<Venue>,
        now: Instant,
        min_interval: Duration,
    ) -> Vec<Venue> {
        let mut scheduled = Vec::new();

        for venue in venues {
            let entry = self.venues.entry(venue).or_default();
            if entry.in_flight {
                continue;
            }

            let within_cooldown = entry
                .last_started_at
                .is_some_and(|last| now.duration_since(last) < min_interval);

            if within_cooldown && !entry.force_refresh {
                continue;
            }

            entry.in_flight = true;
            entry.last_started_at = Some(now);
            entry.force_refresh = false;
            scheduled.push(venue);
        }

        scheduled
    }

    fn complete_venue(&mut self, venue: Venue) -> bool {
        if let Some(entry) = self.venues.get_mut(&venue) {
            entry.in_flight = false;
        }
        !self.any_in_flight()
    }

    fn is_in_flight(&self, venue: Venue) -> bool {
        self.venues.get(&venue).is_some_and(|v| v.in_flight)
    }

    fn any_in_flight(&self) -> bool {
        self.venues.values().any(|v| v.in_flight)
    }
}

fn fetch_ticker_stats_task(
    handles: &AdapterHandles,
    venue: Venue,
    tickers_info: &FxHashMap<Ticker, Option<TickerInfo>>,
) -> Task<Message> {
    let markets_to_fetch = available_markets(venue);
    let requires_contract_sizes = matches!(venue, Venue::Binance | Venue::Mexc);

    let contract_sizes = requires_contract_sizes.then(|| {
        tickers_info
            .iter()
            .filter_map(|(ticker, info)| {
                (ticker.exchange.venue() == venue).then_some(())?;
                let contract_size = info.as_ref()?.contract_size?;
                Some((*ticker, contract_size))
            })
            .collect()
    });

    let handles = handles.clone();
    let fetch = async move {
        handles
            .fetch_ticker_stats(venue, markets_to_fetch, contract_sizes)
            .await
    };

    Task::perform(fetch, move |result| match result {
        Ok(ticker_rows) => Message::UpdateStats(venue, ticker_rows),
        Err(err) => {
            log::error!("Ticker stats fetch failed for {venue:?}: {err}");
            Message::StatsFetchFailed(
                venue,
                InternalError::Fetch(format!("{venue:?}: {}", err.ui_message())),
            )
        }
    })
}

/// Metadata for a venue: served from the on-disk cache when it is enabled and
/// populated, with a background network refresh queued when the cache is
/// stale. Without a cache, the metadata is fetched from the network.
fn fetch_metadata_task_with_cache(
    handles: &AdapterHandles,
    metadata: &MarketMetadata,
    venue: Venue,
) -> Task<Message> {
    if metadata.cache_enabled() {
        let cached = metadata.usable_entries_for(venue);
        if !cached.is_empty() {
            let refresh_pending = metadata.needs_fetch(venue);
            let source = MetadataSource::Cached {
                fetched_at: metadata.last_updated_for(venue).unwrap_or_default(),
                refresh_pending,
            };
            let seed = Task::done(Message::UpdateMetadata(venue, cached, source));
            if refresh_pending {
                return Task::batch([seed, fetch_metadata_task(handles, venue)]);
            }
            return seed;
        }
    }
    fetch_metadata_task(handles, venue)
}

fn fetch_metadata_task(handles: &AdapterHandles, venue: Venue) -> Task<Message> {
    let markets_to_fetch = available_markets(venue);
    let handles = handles.clone();
    let fetch = async move { handles.fetch_ticker_metadata(venue, markets_to_fetch).await };

    Task::perform(fetch, move |result| match result {
        Ok(ticker_info) => Message::UpdateMetadata(venue, ticker_info, MetadataSource::Fresh),
        Err(err) => {
            log::error!("Ticker metadata fetch failed for {venue:?}: {err}");
            Message::MetadataFetchFailed(
                venue,
                InternalError::Fetch(format!("{venue:?}: {}", err.ui_message())),
            )
        }
    })
}
