use super::sparklines::{self, SparklineSlice, SparklineStore};
use crate::{
    modal::pane::mini_tickers_list::RowSelection,
    style::{self, Icon, icon_text},
    widget::tooltip_with_delay,
};
use data::{
    InternalError, MarketMetadata, MetadataSource,
    layout::pane::ContentKind,
    tickers_table::{
        PriceChange, Settings, SortOptions, TickerDisplayData, TickerRowData, calc_search_rank,
        compare_ticker_rows_by_sort, compute_display_data, market_suffix,
    },
};
use exchange::{
    Ticker, TickerInfo, TickerStats,
    adapter::{AdapterHandles, Exchange, MarketKind, Venue},
};
use iced::{
    Alignment, Element, Length, Renderer, Size, Subscription, Task, Theme,
    alignment::{self, Horizontal, Vertical},
    padding,
    widget::{
        Button, Space, button, column, container, row, rule,
        scrollable::{self, AbsoluteOffset},
        space, stack, text, text_input,
    },
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

/// How often to refresh stats while the ticker table is visible (seconds).
const ACTIVE_UPDATE_INTERVAL: u64 = 13;

/// How often to refresh stats while the ticker table is hidden (seconds).
const INACTIVE_UPDATE_INTERVAL: u64 = 300;

/// Wait this long after exchange toggles before firing one merged stats fetch (milliseconds).
const EXCHANGE_TOGGLE_DEBOUNCE_MS: u64 = 1_000;

/// Internal tick for debounce checks and loading-dot animation updates (milliseconds).
const EXCHANGE_TOGGLE_DEBOUNCE_TICK_MS: u64 = 200;

/// Number of extra cards to render for visibility during scrolling
const OVERSCAN_BUFFER: isize = 3;
const CARD_SPACING: f32 = 4.0;
const TICKER_CARD_BODY_HEIGHT: f32 = 56.0;
const TICKER_CARD_HEIGHT: f32 = TICKER_CARD_BODY_HEIGHT + CARD_SPACING;

const EXPANDED_CARD_BODY_HEIGHT: f32 = 260.0;
const EXPANDED_CARD_SPARKLINE_EXTRA: f32 = 92.0;

const FAVORITES_SEPARATOR_HEIGHT: f32 = 12.0;
const FAVORITES_EMPTY_HINT_HEIGHT: f32 = 32.0;

const CONTENT_SPACING: f32 = 8.0;
const TOP_BAR_HEIGHT: f32 = 32.0;
const SORT_FILTER_SPACING: f32 = 8.0;
const SORT_FILTER_BTN_HEIGHT: f32 = 28.0;
const EXCHANGE_FILTER_SPACING: f32 = 4.0;
const SORT_FILTER_SUMMARY_HEIGHT: f32 = 34.0;

const fn sort_and_filter_height() -> f32 {
    let venue_count = Venue::ALL.len() as f32;
    let exchange_filters_h =
        venue_count * SORT_FILTER_BTN_HEIGHT + (venue_count - 1.0) * EXCHANGE_FILTER_SPACING;
    // 2 thick rules (2px), 3 thin rules (1px), sort row, market row, exchange filters, summary
    let rules_h = 2.0 * 2.0 + 3.0 * 1.0;
    let rows_h = SORT_FILTER_BTN_HEIGHT * 2.0 + exchange_filters_h + SORT_FILTER_SUMMARY_HEIGHT;
    // 9 children => 8 gaps of SORT_FILTER_SPACING
    rules_h + rows_h + 8.0 * SORT_FILTER_SPACING
}

const SORT_AND_FILTER_HEIGHT: f32 = sort_and_filter_height();

const COMPACT_ROW_HEIGHT: f32 = 28.0;
const DEFAULT_VIEWPORT_HEIGHT: f32 = 800.0;

const EXCHANGE_UNAVAILABLE_TOOLTIP: &str = "Metadata unavailable.\nCheck logs for details.";

fn available_markets(venue: Venue) -> &'static [MarketKind] {
    match venue {
        Venue::Binance | Venue::Bybit | Venue::Okex => &MarketKind::ALL,
        Venue::Hyperliquid => &[MarketKind::Spot, MarketKind::LinearPerps],
        // Skip metadata fetch for Mexc spot as it requires protobuf for websocket
        // TODO: include after protobuf implementation and Mexc spot markets ready to stream
        Venue::Mexc => &[MarketKind::LinearPerps, MarketKind::InversePerps],
    }
}

pub enum Action {
    TickerSelected(TickerInfo, Option<ContentKind>),
    ErrorOccurred(data::InternalError),
    Fetch(Task<Message>),
    FocusWidget(iced::widget::Id),
}

#[derive(Debug, Clone)]
pub enum Message {
    UpdateSearchQuery(String),
    ChangeSortOption(SortOptions),
    ShowSortingOptions,
    TickerSelected(Ticker, Option<ContentKind>),
    ExpandTickerCard(Option<Ticker>),
    FavoriteTicker(Ticker),
    Scrolled(scrollable::Viewport),
    ToggleMarketFilter(MarketKind),
    ToggleExchangeFilter(Venue),
    DebounceExchangeFetchTick,
    ToggleTable,
    ToggleFavorites,
    FetchStats,
    /// Metadata for a venue, tagged with its origin. A fresh network result
    /// is always applied; a cache seed carries the venue's on-disk freshness
    /// stamp and is applied only if nothing newer has landed. A stale seed is
    /// served immediately; the queued background refresh replaces it when it
    /// lands.
    UpdateMetadata(Venue, HashMap<Ticker, Option<TickerInfo>>, MetadataSource),
    UpdateStats(Venue, HashMap<Ticker, TickerStats>),
    RetryMetadataFetch(Venue),
    MetadataFetchFailed(Venue, data::InternalError),
    StatsFetchFailed(Venue, data::InternalError),
    Sparklines(sparklines::Message),
}

pub struct TickersTable {
    pub metadata: MarketMetadata,
    ticker_rows: Vec<TickerRowData>,
    pub favorited_tickers: FxHashSet<Ticker>,
    display_cache: FxHashMap<Ticker, TickerDisplayData>,
    pub expand_ticker_card: Option<Ticker>,
    scroll_offset: AbsoluteOffset,
    viewport_height: f32,
    pub is_shown: bool,
    unavailable_exchanges: FxHashSet<Venue>,
    selected_exchanges: FxHashSet<Venue>,
    selected_markets: FxHashSet<MarketKind>,
    search_query: String,
    selected_sort_option: SortOptions,
    show_favorites: bool,
    show_sort_options: bool,
    row_index: FxHashMap<Ticker, usize>,
    metadata_fetch_state: MetadataFetchState,
    stats_fetch_state: StatsFetchState,
    sparklines: SparklineStore,
    handles: AdapterHandles,
}

impl TickersTable {
    pub fn new(
        handles: AdapterHandles,
        metadata: MarketMetadata,
        api_http: reqwest::Client,
    ) -> (Self, Task<Message>) {
        Self::new_with_settings(&Settings::default(), handles, metadata, api_http)
    }

    pub fn new_with_settings(
        settings: &Settings,
        handles: AdapterHandles,
        mut metadata: MarketMetadata,
        api_http: reqwest::Client,
    ) -> (Self, Task<Message>) {
        let selected_exchanges = settings.selected_exchanges.to_vec();

        let mut startup_tasks = selected_exchanges
            .iter()
            .map(|venue: &Venue| {
                metadata.begin_fetch(*venue);
                fetch_metadata_task_with_cache(&handles, &metadata, *venue)
            })
            .collect::<Vec<_>>();

        let mut table = Self {
            metadata,
            ticker_rows: Vec::new(),
            display_cache: FxHashMap::default(),
            favorited_tickers: settings.favorited_tickers.iter().cloned().collect(),
            search_query: String::new(),
            show_sort_options: false,
            selected_sort_option: settings.selected_sort_option,
            expand_ticker_card: None,
            scroll_offset: AbsoluteOffset::default(),
            viewport_height: DEFAULT_VIEWPORT_HEIGHT,
            is_shown: false,
            unavailable_exchanges: FxHashSet::default(),
            selected_exchanges: settings.selected_exchanges.iter().cloned().collect(),
            selected_markets: settings.selected_markets.iter().cloned().collect(),
            show_favorites: settings.show_favorites,
            row_index: FxHashMap::default(),
            metadata_fetch_state: MetadataFetchState::default(),
            stats_fetch_state: StatsFetchState::default(),
            sparklines: SparklineStore::new(api_http),
            handles,
        };

        let targets = table.sparkline_targets();
        if let Some(task) = table.sparklines.fetch_stale(targets) {
            startup_tasks.push(task.map(Message::Sparklines));
        }

        (table, Task::batch(startup_tasks))
    }

    pub fn settings(&self) -> Settings {
        Settings {
            favorited_tickers: self.favorited_tickers.iter().copied().collect(),
            show_favorites: self.show_favorites,
            selected_sort_option: self.selected_sort_option,
            selected_exchanges: self.selected_exchanges.iter().cloned().collect(),
            selected_markets: self.selected_markets.iter().cloned().collect(),
        }
    }

    pub fn update(&mut self, message: Message) -> Option<Action> {
        match message {
            Message::UpdateSearchQuery(query) => {
                self.search_query = query.to_uppercase();
                self.sync_visible_sparkline_scale();
            }
            Message::ChangeSortOption(option) => {
                self.change_sort_option(option);
                self.sync_visible_sparkline_scale();
            }
            Message::ShowSortingOptions => {
                self.show_sort_options = !self.show_sort_options;
                self.sync_visible_sparkline_scale();
            }
            Message::ExpandTickerCard(is_ticker) => {
                if self.expand_ticker_card != is_ticker {
                    self.expand_ticker_card = is_ticker;
                    self.sparklines.clear_expanded_cache();
                    self.sync_visible_sparkline_scale();
                }
            }
            Message::FavoriteTicker(ticker) => {
                self.favorite_ticker(ticker);
                self.sync_visible_sparkline_scale();
            }
            Message::Scrolled(viewport) => {
                self.scroll_offset = viewport.absolute_offset();
                self.viewport_height = viewport.bounds().height;
                self.sync_visible_sparkline_scale();
            }
            Message::ToggleMarketFilter(market) => {
                if self.selected_markets.contains(&market) {
                    self.selected_markets.remove(&market);
                    self.sync_visible_sparkline_scale();
                } else {
                    self.selected_markets.insert(market);
                    self.sync_visible_sparkline_scale();
                    let targets = self.sparkline_targets();
                    if let Some(task) = self.sparklines.fetch_stale(targets) {
                        return Some(Action::Fetch(task.map(Message::Sparklines)));
                    }
                }
            }
            Message::ToggleExchangeFilter(exch) => {
                if self.unavailable_exchanges.contains(&exch) {
                    return None;
                }

                let was_selected = self.selected_exchanges.contains(&exch);

                if was_selected {
                    self.selected_exchanges.remove(&exch);
                    self.stats_fetch_state.on_exchange_disabled(exch);
                    self.sync_visible_sparkline_scale();
                } else {
                    self.selected_exchanges.insert(exch);
                    self.sync_visible_sparkline_scale();

                    let mut tasks = Vec::new();
                    let targets = self.sparkline_targets();
                    if let Some(task) = self.sparklines.fetch_stale(targets) {
                        tasks.push(task.map(Message::Sparklines));
                    }

                    if self.metadata.needs_fetch(exch) {
                        if self.metadata.begin_fetch(exch) {
                            tasks.push(fetch_metadata_task_with_cache(
                                &self.handles,
                                &self.metadata,
                                exch,
                            ));
                        }
                    } else {
                        self.stats_fetch_state
                            .on_exchange_enabled(exch, Instant::now());
                    }

                    if !tasks.is_empty() {
                        return Some(Action::Fetch(Task::batch(tasks)));
                    }
                }
            }
            Message::DebounceExchangeFetchTick => {
                self.metadata_fetch_state
                    .tick_loading_phase(self.metadata.any_in_flight());
                self.stats_fetch_state.tick_loading_phase();

                if !self.stats_fetch_state.debounce_is_ready(Instant::now()) {
                    return None;
                }

                self.stats_fetch_state.clear_debounce();

                if let Some(task) = self.selected_stats_fetch_task() {
                    return Some(Action::Fetch(task));
                }
            }
            Message::ToggleFavorites => {
                self.show_favorites = !self.show_favorites;
                self.sync_visible_sparkline_scale();
            }
            Message::TickerSelected(ticker, content) => {
                let ticker_info = self.metadata.tickers().get(&ticker).cloned().flatten();

                if let Some(ticker_info) = ticker_info {
                    return Some(Action::TickerSelected(ticker_info, content));
                } else {
                    log::warn!(
                        "Ticker info not found for {ticker:?} on {:?}",
                        ticker.exchange
                    );
                }
            }
            Message::ToggleTable => {
                self.is_shown = !self.is_shown;

                if self.is_shown {
                    self.display_cache.clear();
                    for row in self.ticker_rows.iter_mut() {
                        row.previous_stats = None;
                        let precision = self
                            .metadata
                            .tickers()
                            .get(&row.ticker)
                            .and_then(|info| info.as_ref().map(|ti| ti.min_ticksize));
                        self.display_cache.insert(
                            row.ticker,
                            compute_display_data(&row.ticker, &row.stats, None, precision),
                        );
                    }

                    self.sync_visible_sparkline_scale();

                    let targets = self.sparkline_targets();
                    if let Some(task) = self.sparklines.fetch_stale(targets) {
                        return Some(Action::Fetch(Task::batch([
                            iced::widget::operation::focus("full_ticker_search_box"),
                            task.map(Message::Sparklines),
                        ])));
                    }

                    return Some(Action::FocusWidget("full_ticker_search_box".into()));
                } else {
                    self.sparklines.clear_all_caches();
                }
            }
            Message::FetchStats => {
                if let Some(task) = self.selected_stats_fetch_task() {
                    return Some(Action::Fetch(task));
                }
            }
            Message::RetryMetadataFetch(venue) => {
                if self.unavailable_exchanges.contains(&venue) && self.metadata.begin_fetch(venue) {
                    self.selected_exchanges.insert(venue);
                    return Some(Action::Fetch(fetch_metadata_task(&self.handles, venue)));
                }
            }
            Message::UpdateStats(venue, stats) => {
                let can_sort = self.stats_fetch_state.complete_venue(venue);
                self.update_ticker_rows(venue, stats);

                if can_sort {
                    self.sort_ticker_rows();
                }
                self.sync_visible_sparkline_scale();
            }
            Message::StatsFetchFailed(venue, err) => {
                let can_sort = self.stats_fetch_state.complete_venue(venue);

                if can_sort {
                    self.sort_ticker_rows();
                }

                return Some(Action::ErrorOccurred(err));
            }
            Message::UpdateMetadata(venue, info, source) => {
                self.metadata.ingest(venue, &info, source);

                if !matches!(
                    source,
                    MetadataSource::Cached {
                        refresh_pending: true,
                        ..
                    }
                ) {
                    self.complete_metadata_fetch(venue);
                }

                if self.selected_exchanges.contains(&venue) {
                    let venues = std::iter::once(venue).collect::<FxHashSet<_>>();
                    let mut tasks = Vec::new();
                    if let Some(task) = self.build_stats_fetch_task(venues) {
                        tasks.push(task);
                    }
                    let targets = self.sparkline_targets();
                    if let Some(task) = self.sparklines.fetch_stale(targets) {
                        tasks.push(task.map(Message::Sparklines));
                    }
                    if !tasks.is_empty() {
                        return Some(Action::Fetch(Task::batch(tasks)));
                    }
                }
            }
            Message::MetadataFetchFailed(venue, err) => {
                self.metadata.complete_fetch(venue);

                if self.metadata.usable_entries_for(venue).is_empty() {
                    self.unavailable_exchanges.insert(venue);
                    self.stats_fetch_state.on_exchange_disabled(venue);
                    return Some(Action::ErrorOccurred(err));
                }

                log::warn!(
                    "Ticker metadata refresh failed for {venue:?}, continuing with cached data: {err}"
                );
            }
            Message::Sparklines(msg) => {
                let selected = self.sparkline_targets();
                let task = self.sparklines.update(msg, selected);
                self.sync_visible_sparkline_scale();
                if let Some(task) = task {
                    return Some(Action::Fetch(task.map(Message::Sparklines)));
                }
            }
        }
        None
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let stats_fetch = iced::time::every(Duration::from_secs(if self.is_shown {
            ACTIVE_UPDATE_INTERVAL
        } else {
            INACTIVE_UPDATE_INTERVAL
        }))
        .map(|_| Message::FetchStats);

        let debounce_tick =
            iced::time::every(Duration::from_millis(EXCHANGE_TOGGLE_DEBOUNCE_TICK_MS))
                .map(|_| Message::DebounceExchangeFetchTick);

        let mut subs = vec![stats_fetch, debounce_tick];
        if self.is_shown {
            subs.push(SparklineStore::subscription().map(Message::Sparklines));
        }

        Subscription::batch(subs)
    }

    fn sparkline_targets(&self) -> Vec<(Venue, MarketKind)> {
        self.selected_exchanges
            .iter()
            .copied()
            .filter(|venue| !self.unavailable_exchanges.contains(venue))
            .flat_map(|venue| {
                available_markets(venue)
                    .iter()
                    .copied()
                    .filter(|market| self.selected_markets.contains(market))
                    .map(move |market| (venue, market))
            })
            .collect()
    }

    pub fn theme_updated(&mut self) {
        self.sparklines.clear_bg_caches();
        self.sparklines.clear_expanded_cache();
    }

    pub fn collapse_or_hide(&mut self) -> bool {
        if self.expand_ticker_card.take().is_some() {
            self.sparklines.clear_expanded_cache();
            self.sync_visible_sparkline_scale();
            true
        } else if self.is_shown {
            self.is_shown = false;
            self.sparklines.clear_all_caches();
            true
        } else {
            false
        }
    }

    fn sync_visible_sparkline_scale(&mut self) {
        if !self.is_shown {
            return;
        }

        self.sparklines.sync_time_buckets();

        let (new_max, window_tickers) = {
            let (fav_rows, rest_rows) = self.filtered_rows(&self.search_query, None);
            let fav_n = fav_rows.len();
            let total_rows = fav_n + rest_rows.len();
            let sep_block_height = self.separator_height(fav_n);
            let now_secs = self.sparklines.now_secs();
            let vcfg =
                self.build_virtual_list_config(&fav_rows, &rest_rows, sep_block_height, now_secs);
            let win = vcfg.window(self.scroll_offset.y, self.viewport_height, total_rows);

            let row_at = |data_idx: usize| {
                if data_idx < fav_n {
                    fav_rows[data_idx]
                } else {
                    rest_rows[data_idx - fav_n]
                }
            };

            let window_tickers = (win.first..win.last)
                .filter_map(|idx| match vcfg.virtual_to_item(idx) {
                    VirtualItemIndex::Row(data_idx) => Some(row_at(data_idx).ticker),
                    VirtualItemIndex::Gap => None,
                })
                .collect::<Vec<_>>();

            let max_rel_range = (win.visible_first..win.visible_last)
                .filter_map(|idx| match vcfg.virtual_to_item(idx) {
                    VirtualItemIndex::Row(data_idx) => self
                        .sparklines
                        .visible_slice(&row_at(data_idx).ticker, now_secs)
                        .map(|s| s.rel_range),
                    VirtualItemIndex::Gap => None,
                })
                .fold(0.0_f32, f32::max);

            (max_rel_range, window_tickers)
        };

        self.sparklines.sync_visible_window(&window_tickers, new_max);
    }

    fn build_virtual_list_config(
        &self,
        fav_rows: &[&TickerRowData],
        rest_rows: &[&TickerRowData],
        sep_block_height: f32,
        now_secs: u64,
    ) -> VirtualListConfig {
        let fav_n = fav_rows.len();
        let gap = if self.show_favorites {
            Some((fav_n, sep_block_height + CARD_SPACING))
        } else {
            None
        };
        let expanded = self.expand_ticker_card.and_then(|expanded_ticker| {
            let data_idx = fav_rows
                .iter()
                .position(|r| r.ticker == expanded_ticker)
                .or_else(|| {
                    rest_rows
                        .iter()
                        .position(|r| r.ticker == expanded_ticker)
                        .map(|i| fav_n + i)
                })?;
            let virt_idx = match gap {
                Some((gap_idx, _)) if data_idx >= gap_idx => data_idx + 1,
                _ => data_idx,
            };
            let has_sparkline = self
                .sparklines
                .visible_slice(&expanded_ticker, now_secs)
                .is_some();
            let body_h = EXPANDED_CARD_BODY_HEIGHT
                + if has_sparkline {
                    EXPANDED_CARD_SPARKLINE_EXTRA
                } else {
                    0.0
                };
            Some((virt_idx, body_h + CARD_SPACING))
        });

        VirtualListConfig {
            row_height: TICKER_CARD_HEIGHT,
            header_offset: self.header_offset(),
            overscan: OVERSCAN_BUFFER as usize,
            gap,
            expanded,
        }
    }

    pub fn is_metadata_loading(&self) -> bool {
        self.metadata.any_in_flight()
    }

    /// The most recent metadata freshness stamp across the selected venues.
    pub fn last_metadata_update(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.metadata.latest_update_for(&self.selected_exchanges)
    }

    /// Refetch metadata for all selected venues now, bypassing the cache.
    /// Venues already being fetched are skipped; results merge in and stamp
    /// freshness, so the on-disk cache is refreshed on shutdown.
    pub fn force_refresh_metadata(&mut self) -> Option<Task<Message>> {
        let tasks = self
            .selected_exchanges
            .iter()
            .copied()
            .filter(|venue| self.metadata.begin_fetch(*venue))
            .map(|venue| fetch_metadata_task(&self.handles, venue))
            .collect::<Vec<_>>();

        (!tasks.is_empty()).then(|| Task::batch(tasks))
    }

    fn complete_metadata_fetch(&mut self, venue: Venue) {
        self.metadata.complete_fetch(venue);
        self.unavailable_exchanges.remove(&venue);
    }

    fn selected_stats_fetch_task(&mut self) -> Option<Task<Message>> {
        let selected_venues = self
            .metadata
            .tickers()
            .keys()
            .map(|t| t.exchange.venue())
            .filter(|venue| {
                self.selected_exchanges.contains(venue)
                    && !self.unavailable_exchanges.contains(venue)
            })
            .collect::<FxHashSet<_>>();

        self.build_stats_fetch_task(selected_venues)
    }

    fn build_stats_fetch_task(&mut self, venues: FxHashSet<Venue>) -> Option<Task<Message>> {
        if venues.is_empty() {
            return None;
        }

        let now = Instant::now();
        let min_interval = Duration::from_secs(ACTIVE_UPDATE_INTERVAL);

        let scheduled = self
            .stats_fetch_state
            .schedule_venues(venues, now, min_interval);

        if scheduled.is_empty() {
            return None;
        }

        let fetch_tasks = scheduled
            .into_iter()
            .map(|venue| fetch_ticker_stats_task(&self.handles, venue, self.metadata.tickers()))
            .collect::<Vec<Task<Message>>>();

        Some(Task::batch(fetch_tasks))
    }

    fn change_sort_option(&mut self, option: SortOptions) {
        if self.selected_sort_option == option {
            self.selected_sort_option = match self.selected_sort_option {
                SortOptions::VolumeDesc => SortOptions::VolumeAsc,
                SortOptions::VolumeAsc => SortOptions::VolumeDesc,
                SortOptions::ChangeDesc => SortOptions::ChangeAsc,
                SortOptions::ChangeAsc => SortOptions::ChangeDesc,
            };
        } else {
            self.selected_sort_option = option;
        }

        self.sort_ticker_rows();
    }

    fn favorite_ticker(&mut self, ticker: Ticker) {
        if let Some(&idx) = self.row_index.get(&ticker) {
            let row = &mut self.ticker_rows[idx];
            row.is_favorited = !row.is_favorited;

            if row.is_favorited {
                self.favorited_tickers.insert(ticker);
            } else {
                self.favorited_tickers.remove(&ticker);
            }
        }
    }

    fn update_ticker_rows(&mut self, venue: Venue, stats: HashMap<Ticker, TickerStats>) {
        let iter = stats.into_iter().filter(|(t, _)| {
            self.metadata.tickers().contains_key(t) && t.exchange.venue() == venue
        });

        for (ticker, new_stats) in iter {
            let precision = self
                .metadata
                .tickers()
                .get(&ticker)
                .and_then(|info| info.as_ref().map(|ti| ti.min_ticksize));

            if let Some(&idx) = self.row_index.get(&ticker) {
                let row = &mut self.ticker_rows[idx];
                let previous_price = Some(row.stats.mark_price);
                row.previous_stats = Some(row.stats);
                row.stats = new_stats;

                let new_display =
                    compute_display_data(&ticker, &row.stats, previous_price, precision);
                let new_positive = new_display.card_color_alpha >= 0.0;
                if let Some(old_display) = self.display_cache.insert(ticker, new_display)
                    && (old_display.card_color_alpha >= 0.0) != new_positive
                {
                    self.sparklines
                        .clear_ticker_cache(&ticker, self.expand_ticker_card == Some(ticker));
                }
            } else {
                let new_row = TickerRowData {
                    exchange: ticker.exchange,
                    ticker,
                    stats: new_stats,
                    previous_stats: None,
                    is_favorited: self.favorited_tickers.contains(&ticker),
                };
                self.ticker_rows.push(new_row);
                let idx = self.ticker_rows.len() - 1;
                self.row_index.insert(ticker, idx);

                self.display_cache.insert(
                    ticker,
                    compute_display_data(&ticker, &self.ticker_rows[idx].stats, None, precision),
                );
            }
        }
    }

    fn sort_ticker_rows(&mut self) {
        self.ticker_rows
            .sort_unstable_by(|a, b| compare_ticker_rows_by_sort(a, b, self.selected_sort_option));
        self.rebuild_index();
    }

    fn rebuild_index(&mut self) {
        self.row_index.clear();
        for (i, row) in self.ticker_rows.iter().enumerate() {
            self.row_index.insert(row.ticker, i);
        }
    }
}

impl TickersTable {
    /// Full table view with search, sorting, and filtering options.
    pub fn view(&self, bounds: Size) -> Element<'_, Message> {
        let (fav_rows, rest_rows) = self.filtered_rows(&self.search_query, None);
        let fav_n = fav_rows.len();
        let rest_n = rest_rows.len();
        let has_any_favorites = !self.favorited_tickers.is_empty();

        let top_bar = self.top_bar();
        let sort_and_filter = self.sort_and_filter_col(fav_n, rest_n);

        let sep_block_height = self.separator_height(fav_n);
        let now_secs = self.sparklines.now_secs();
        let virtual_list_cfg =
            self.build_virtual_list_config(&fav_rows, &rest_rows, sep_block_height, now_secs);
        let total_rows = fav_n + rest_n;
        let win = virtual_list_cfg.window(self.scroll_offset.y, bounds.height, total_rows);

        let list = self.virtual_list(
            &virtual_list_cfg,
            win,
            &fav_rows,
            &rest_rows,
            sep_block_height,
            has_any_favorites,
            now_secs,
        );

        let mut content = column![top_bar]
            .spacing(CONTENT_SPACING)
            .padding(padding::right(8))
            .width(Length::Fill);

        if self.show_sort_options {
            content = content.push(sort_and_filter);
        }
        content = content.push(list);

        scrollable::Scrollable::with_direction(
            content,
            scrollable::Direction::Vertical(
                scrollable::Scrollbar::new().width(8).scroller_width(6),
            ),
        )
        .on_scroll(Message::Scrolled)
        .style(style::scroll_bar)
        .into()
    }

    #[allow(clippy::too_many_arguments)]
    fn virtual_list<'a>(
        &'a self,
        vcfg: &VirtualListConfig,
        win: VirtualWindow,
        fav_rows: &[&'a TickerRowData],
        rest_rows: &[&'a TickerRowData],
        sep_block_height: f32,
        has_any_favorites: bool,
        now_secs: u64,
    ) -> Element<'a, Message> {
        let fav_n = fav_rows.len();

        let mut cards = column![].spacing(CARD_SPACING);
        if win.top_space > 0.0 {
            cards = cards.push(
                Space::new()
                    .width(Length::Shrink)
                    .height(Length::Fixed((win.top_space - CARD_SPACING).max(0.0))),
            );
        }

        for idx in win.first..win.last {
            match vcfg.virtual_to_item(idx) {
                VirtualItemIndex::Gap => {
                    cards = cards.push(Self::favorites_block_separator(
                        fav_n,
                        sep_block_height,
                        has_any_favorites,
                    ));
                }
                VirtualItemIndex::Row(data_idx) => {
                    let row_ref = if data_idx < fav_n {
                        fav_rows[data_idx]
                    } else {
                        rest_rows[data_idx - fav_n]
                    };
                    if let Some(display_data) = self.display_cache.get(&row_ref.ticker) {
                        cards = cards.push(self.ticker_card_container(
                            row_ref.exchange,
                            &row_ref.ticker,
                            display_data,
                            row_ref.is_favorited,
                            now_secs,
                            self.sparklines.max_rel_range(),
                        ));
                    }
                }
            }
        }

        if win.bottom_space > 0.0 {
            cards = cards.push(
                Space::new()
                    .width(Length::Shrink)
                    .height(Length::Fixed((win.bottom_space - CARD_SPACING).max(0.0))),
            );
        }
        cards.into()
    }

    fn market_filter_btn<'a>(&'a self, label: &'a str, market: MarketKind) -> Button<'a, Message> {
        let selected = self.selected_markets.contains(&market);

        button(text(label).align_x(Alignment::Center))
            .on_press(Message::ToggleMarketFilter(market))
            .style(move |theme, status| style::button::transparent(theme, status, selected))
    }

    fn exchange_filter_btn<'a>(&'a self, venue: Venue) -> Element<'a, Message> {
        let unavailable = self.unavailable_exchanges.contains(&venue);
        let selected = self.selected_exchanges.contains(&venue);
        let stats_loading = self.stats_fetch_state.is_in_flight(venue);
        let metadata_loading = self.metadata.is_in_flight(venue);

        let mut content = row![
            icon_text(style::venue_icon(venue), 12).align_x(Alignment::Center),
            text(venue.to_string()),
        ]
        .spacing(4)
        .width(Length::Fill)
        .align_y(Vertical::Center);

        if metadata_loading {
            content = content.push(text(self.metadata_fetch_state.loading_dots()));
        } else if stats_loading {
            content = content.push(text(self.stats_fetch_state.loading_dots()));
        } else if unavailable {
            let unavailable_mark = text("!").style(move |theme: &Theme| {
                let palette = theme.extended_palette();
                iced::widget::text::Style {
                    color: Some(palette.danger.base.color),
                }
            });
            content = content.push(unavailable_mark);
        }

        if selected && !unavailable {
            content = content
                .push(space::horizontal())
                .push(container(icon_text(Icon::Checkmark, 12)));
        }

        let btn = button(content)
            .style(move |theme, status| style::button::modifier(theme, status, selected))
            .width(Length::Fill)
            .height(Length::Fixed(SORT_FILTER_BTN_HEIGHT));

        let btn = if unavailable {
            btn
        } else {
            btn.on_press(Message::ToggleExchangeFilter(venue))
        };

        let btn_with_tooltip = tooltip_with_delay(
            btn,
            if unavailable {
                Some(EXCHANGE_UNAVAILABLE_TOOLTIP)
            } else {
                None
            },
            iced::widget::tooltip::Position::Top,
            Duration::from_millis(250),
        );

        let row_content: Element<'a, Message> = if unavailable {
            let retry_btn = button(text("Retry"))
                .style(move |theme, status| style::button::bordered_toggle(theme, status, false));

            let retry_btn = if metadata_loading {
                retry_btn
            } else {
                retry_btn.on_press(Message::RetryMetadataFetch(venue))
            };

            let controls = row![retry_btn]
                .spacing(2)
                .align_y(Vertical::Center)
                .width(Length::Shrink);

            row![container(btn_with_tooltip).width(Length::Fill), controls]
                .spacing(4)
                .align_y(Vertical::Center)
                .into()
        } else {
            btn_with_tooltip
        };

        container(row_content)
            .padding(2)
            .style(style::dragger_row_container)
            .into()
    }

    fn separator_height(&self, fav_n: usize) -> f32 {
        if self.show_favorites {
            FAVORITES_SEPARATOR_HEIGHT
                + if fav_n == 0 {
                    FAVORITES_EMPTY_HINT_HEIGHT
                } else {
                    0.0
                }
        } else {
            0.0
        }
    }

    fn favorites_block_separator<'a>(
        fav_n: usize,
        sep_block_height: f32,
        has_any_favorites: bool,
    ) -> Element<'a, Message> {
        let col = if fav_n == 0 {
            let hint = if has_any_favorites {
                "No favorited tickers match filters"
            } else {
                "Favorited tickers will appear here"
            };
            column![
                text(hint).size(crate::style::text_size::SMALL),
                rule::horizontal(2.0).style(style::split_ruler),
            ]
            .spacing(8)
            .align_x(Horizontal::Center)
            .width(Length::Fill)
        } else {
            column![rule::horizontal(2.0).style(style::split_ruler),]
                .align_x(Horizontal::Center)
                .spacing(16)
                .width(Length::Fill)
        };

        container(col)
            .width(Length::Fill)
            .height(Length::Fixed(sep_block_height))
            .padding(padding::top(if fav_n == 0 { 12 } else { 4 }))
            .into()
    }

    fn sort_and_filter_col(&self, fav_n: usize, rest_n: usize) -> Element<'_, Message> {
        let volume_sort_button = self.sort_btn("Volume", SortOptions::VolumeAsc);
        let volume_sort = volume_sort_button.style(move |theme, status| {
            style::button::transparent(
                theme,
                status,
                matches!(
                    self.selected_sort_option,
                    SortOptions::VolumeAsc | SortOptions::VolumeDesc
                ),
            )
        });

        let change_sort_button = self.sort_btn("Change", SortOptions::ChangeAsc);
        let daily_change = change_sort_button.style(move |theme, status| {
            style::button::transparent(
                theme,
                status,
                matches!(
                    self.selected_sort_option,
                    SortOptions::ChangeAsc | SortOptions::ChangeDesc
                ),
            )
        });

        let spot_market_button = self.market_filter_btn("Spot", MarketKind::Spot);
        let linear_markets_btn = self.market_filter_btn("Linear", MarketKind::LinearPerps);
        let inverse_markets_btn = self.market_filter_btn("Inverse", MarketKind::InversePerps);

        let exchange_filters = {
            let mut col = column![];
            for venue in Venue::ALL {
                col = col.push(self.exchange_filter_btn(venue));
            }
            col.spacing(EXCHANGE_FILTER_SPACING)
        };

        let total = rest_n + fav_n;

        let summary = container(
            text(if total == 0 {
                "No tickers match filters".to_string()
            } else {
                let ticker_str = if total == 1 { "ticker" } else { "tickers" };
                let exchanges = self.selected_exchanges.len();
                let exchange_str = if exchanges == 1 {
                    "exchange"
                } else {
                    "exchanges"
                };
                format!(
                    "Showing {} {} from {} {}",
                    total, ticker_str, exchanges, exchange_str
                )
            })
            .align_x(Alignment::Center),
        )
        .height(Length::Fixed(SORT_FILTER_SUMMARY_HEIGHT))
        .align_y(Vertical::Center);

        container(
            column![
                rule::horizontal(2.0).style(style::split_ruler),
                row![
                    Space::new()
                        .width(Length::FillPortion(2))
                        .height(Length::Shrink),
                    volume_sort.height(Length::Fixed(SORT_FILTER_BTN_HEIGHT)),
                    Space::new()
                        .width(Length::FillPortion(1))
                        .height(Length::Shrink),
                    daily_change.height(Length::Fixed(SORT_FILTER_BTN_HEIGHT)),
                    Space::new()
                        .width(Length::FillPortion(2))
                        .height(Length::Shrink),
                ]
                .spacing(4)
                .height(Length::Fixed(SORT_FILTER_BTN_HEIGHT)),
                rule::horizontal(1.0).style(style::split_ruler),
                row![
                    spot_market_button
                        .width(Length::Fill)
                        .height(Length::Fixed(SORT_FILTER_BTN_HEIGHT)),
                    linear_markets_btn
                        .width(Length::Fill)
                        .height(Length::Fixed(SORT_FILTER_BTN_HEIGHT)),
                    inverse_markets_btn
                        .width(Length::Fill)
                        .height(Length::Fixed(SORT_FILTER_BTN_HEIGHT)),
                ]
                .spacing(4)
                .height(Length::Fixed(SORT_FILTER_BTN_HEIGHT)),
                rule::horizontal(1.0).style(style::split_ruler),
                exchange_filters,
                rule::horizontal(1.0).style(style::split_ruler),
                summary,
                rule::horizontal(2.0).style(style::split_ruler),
            ]
            .align_x(Alignment::Center)
            .spacing(SORT_FILTER_SPACING),
        )
        .height(Length::Fixed(SORT_AND_FILTER_HEIGHT))
        .into()
    }

    fn sort_btn<'a>(
        &'a self,
        label: &'a str,
        sort_option: SortOptions,
    ) -> Button<'a, Message, Theme, Renderer> {
        let (asc_variant, desc_variant) = match sort_option {
            SortOptions::VolumeAsc => (SortOptions::VolumeAsc, SortOptions::VolumeDesc),
            SortOptions::ChangeAsc => (SortOptions::ChangeAsc, SortOptions::ChangeDesc),
            _ => (sort_option, sort_option), // fallback
        };

        button(
            row![
                text(label),
                icon_text(
                    if self.selected_sort_option == desc_variant {
                        Icon::SortDesc
                    } else {
                        Icon::SortAsc
                    },
                    14
                )
            ]
            .spacing(4)
            .align_y(Vertical::Center),
        )
        .on_press(Message::ChangeSortOption(asc_variant))
    }

    fn header_offset(&self) -> f32 {
        TOP_BAR_HEIGHT
            + CONTENT_SPACING
            + if self.show_sort_options {
                SORT_AND_FILTER_HEIGHT + CONTENT_SPACING
            } else {
                0.0
            }
    }

    fn top_bar(&self) -> Element<'_, Message> {
        row![
            text_input("Search for a ticker...", &self.search_query)
                .style(|theme, status| style::validated_text_input(theme, status, true))
                .on_input(Message::UpdateSearchQuery)
                .id("full_ticker_search_box")
                .align_x(Horizontal::Left)
                .padding(6),
            button(
                icon_text(Icon::Sort, 14)
                    .align_x(Horizontal::Center)
                    .align_y(Vertical::Center)
            )
            .height(28)
            .width(28)
            .on_press(Message::ShowSortingOptions)
            .style(move |theme, status| style::button::transparent(
                theme,
                status,
                self.show_sort_options
            )),
            button(
                icon_text(Icon::StarFilled, 12)
                    .align_x(Horizontal::Center)
                    .align_y(Vertical::Center)
            )
            .width(28)
            .height(28)
            .on_press(Message::ToggleFavorites)
            .style(move |theme, status| {
                style::button::transparent(theme, status, self.show_favorites)
            })
        ]
        .align_y(Vertical::Center)
        .spacing(4)
        .height(Length::Fixed(TOP_BAR_HEIGHT))
        .into()
    }

    fn filtered_rows<'a>(
        &'a self,
        search_upper: &str,
        excluded: Option<&FxHashSet<Ticker>>,
    ) -> (Vec<&'a TickerRowData>, Vec<&'a TickerRowData>) {
        let matches_market =
            |row: &TickerRowData| self.selected_markets.contains(&row.ticker.market_type());
        let matches_exchange =
            |row: &TickerRowData| self.selected_exchanges.contains(&row.exchange.venue());

        if search_upper.is_empty() {
            let mut fav_rows = Vec::new();
            let mut rest_rows = Vec::new();
            for row in &self.ticker_rows {
                if excluded.is_some_and(|ex| ex.contains(&row.ticker))
                    || !matches_market(row)
                    || !matches_exchange(row)
                {
                    continue;
                }
                if self.show_favorites && row.is_favorited {
                    fav_rows.push(row);
                } else {
                    rest_rows.push(row);
                }
            }
            return (fav_rows, rest_rows);
        }

        // Collect fav_rows with search ranks
        let mut fav_rows: Vec<_> = if self.show_favorites {
            self.ticker_rows
                .iter()
                .filter(|row| {
                    row.is_favorited
                        && !excluded.is_some_and(|ex| ex.contains(&row.ticker))
                        && matches_market(row)
                        && matches_exchange(row)
                })
                .filter_map(|row| {
                    calc_search_rank(&row.ticker, search_upper).map(|rank| (row, rank))
                })
                .collect()
        } else {
            Vec::new()
        };

        // Sort by (match bucket/pos), then selected sort, then length as last resort
        fav_rows.sort_by(|(a, ra), (b, rb)| {
            (ra.bucket, ra.pos)
                .cmp(&(rb.bucket, rb.pos))
                .then_with(|| compare_ticker_rows_by_sort(a, b, self.selected_sort_option))
                .then_with(|| ra.len.cmp(&rb.len))
        });
        let fav_rows: Vec<&TickerRowData> = fav_rows.into_iter().map(|(row, _)| row).collect();

        // Collect rest_rows with search ranks
        let mut rest_rows: Vec<_> = self
            .ticker_rows
            .iter()
            .filter(|row| {
                (!self.show_favorites || !row.is_favorited)
                    && !excluded.is_some_and(|ex| ex.contains(&row.ticker))
                    && matches_market(row)
                    && matches_exchange(row)
            })
            .filter_map(|row| calc_search_rank(&row.ticker, search_upper).map(|rank| (row, rank)))
            .collect();

        // Sort by (match bucket/pos), then selected sort, then length as last resort
        rest_rows.sort_by(|(a, ra), (b, rb)| {
            (ra.bucket, ra.pos)
                .cmp(&(rb.bucket, rb.pos))
                .then_with(|| compare_ticker_rows_by_sort(a, b, self.selected_sort_option))
                .then_with(|| ra.len.cmp(&rb.len))
        });
        let rest_rows: Vec<&TickerRowData> = rest_rows.into_iter().map(|(row, _)| row).collect();

        (fav_rows, rest_rows)
    }

    fn ticker_card_container<'a>(
        &'a self,
        exchange: Exchange,
        ticker: &'a Ticker,
        display_data: &'a TickerDisplayData,
        is_fav: bool,
        now_secs: u64,
        max_rel_range: f32,
    ) -> Element<'a, Message> {
        if let Some(selected_ticker) = &self.expand_ticker_card {
            let selected_exchange = selected_ticker.exchange;
            if ticker == selected_ticker && exchange == selected_exchange {
                let sparkline = self.sparklines.visible_slice(ticker, now_secs);
                return container(self.expanded_ticker_card(
                    ticker,
                    display_data,
                    is_fav,
                    sparkline,
                ))
                .style(style::ticker_card)
                .into();
            }
        }
        let sparkline = self.sparklines.visible_slice(ticker, now_secs);
        let bg_cache = self.sparklines.bg_cache(ticker);
        Self::ticker_card(ticker, display_data, sparkline, bg_cache, max_rel_range)
    }

    fn ticker_card<'a>(
        ticker: &Ticker,
        display_data: &'a TickerDisplayData,
        sparkline: Option<SparklineSlice<'a>>,
        bg_cache: Option<&'a iced::widget::canvas::Cache>,
        max_rel_range: f32,
    ) -> Element<'a, Message> {
        let color_column = container(column![])
            .height(Length::Fill)
            .width(Length::Fixed(2.0))
            .style(move |theme| style::ticker_card_bar(theme, display_data.card_color_alpha));

        let price_display =
            if let Some(unchanged_part) = display_data.price_unchanged_part.as_deref() {
                let changed_part = display_data
                    .price_changed_part
                    .as_deref()
                    .unwrap_or_default();
                if changed_part.is_empty() {
                    row![text(unchanged_part)]
                } else {
                    row![
                        text(unchanged_part),
                        text(changed_part).style(move |theme: &Theme| {
                            let palette = theme.extended_palette();
                            iced::widget::text::Style {
                                color: Some(match display_data.price_change.as_ref() {
                                    Some(PriceChange::Increased) => palette.success.base.color,
                                    Some(PriceChange::Decreased) => palette.danger.base.color,
                                    _ => palette.background.base.text,
                                }),
                            }
                        })
                    ]
                }
            } else {
                row![text("-")]
            };

        let icon = icon_text(style::venue_icon(ticker.exchange.venue()), 12);
        let display_ticker = {
            if display_data.display_ticker.chars().count() >= 11 {
                let truncated: String = display_data.display_ticker.chars().take(9).collect();
                format!("{}...", truncated)
            } else {
                format!(
                    "{}{}",
                    display_data.display_ticker,
                    market_suffix(ticker.market_type())
                )
            }
        };

        let text_content: Element<'a, Message> = column![
            row![
                row![icon, text(display_ticker),]
                    .spacing(2)
                    .align_y(alignment::Vertical::Center),
                Space::new().width(Length::Fill).height(Length::Shrink),
                text(&display_data.daily_change_pct),
            ]
            .spacing(4)
            .align_y(alignment::Vertical::Center),
            row![
                price_display,
                Space::new().width(Length::Fill).height(Length::Shrink),
                text(&display_data.volume_display),
            ]
            .spacing(4),
        ]
        .padding(padding::top(4).bottom(4))
        .spacing(4)
        .into();

        let body_content: Element<'a, Message> = match sparkline {
            Some(slice) => {
                let sparkline_bg = SparklineStore::canvas_bg(
                    slice,
                    bg_cache,
                    max_rel_range,
                    display_data.card_color_alpha >= 0.0,
                );

                stack![sparkline_bg, text_content]
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into()
            }
            None => text_content,
        };

        let button_body: Element<'a, Message> = row![
            color_column,
            container(body_content)
                .padding(padding::left(8).right(8))
                .width(Length::Fill)
                .height(Length::Fill),
        ]
        .align_y(Alignment::Center)
        .into();

        container(
            button(button_body)
                .style(style::button::ticker_card)
                .on_press(Message::ExpandTickerCard(Some(*ticker))),
        )
        .height(Length::Fixed(TICKER_CARD_BODY_HEIGHT))
        .into()
    }

    fn expanded_ticker_card<'a>(
        &'a self,
        ticker: &Ticker,
        display_data: &'a TickerDisplayData,
        is_fav: bool,
        sparkline: Option<SparklineSlice<'a>>,
    ) -> Element<'a, Message> {
        let (ticker_str, market) = ticker.display_symbol_and_type();
        let exchange_icon = style::venue_icon(ticker.exchange.venue());

        let init_content_btn = |content: ContentKind, ticker: Ticker, width: f32| {
            let label = content.to_string();
            button(text(label).align_x(Horizontal::Center))
                .on_press(Message::TickerSelected(ticker, Some(content)))
                .width(Length::Fixed(width))
        };

        let mut content = column![
            row![
                button(icon_text(Icon::Return, 11))
                    .on_press(Message::ExpandTickerCard(None))
                    .style(move |theme, status| style::button::transparent(theme, status, false)),
                button(if is_fav {
                    icon_text(Icon::StarFilled, 11)
                } else {
                    icon_text(Icon::Star, 11)
                })
                .on_press(Message::FavoriteTicker(*ticker))
                .style(move |theme, status| { style::button::transparent(theme, status, false) }),
            ]
            .spacing(2),
            row![
                icon_text(exchange_icon, 12),
                text(
                    ticker_str
                        + " "
                        + &market.to_string()
                        + match market {
                            MarketKind::Spot => "",
                            MarketKind::LinearPerps | MarketKind::InversePerps => " Perp",
                        }
                ),
            ]
            .spacing(2),
        ]
        .padding(padding::top(8).right(16).left(16).bottom(16))
        .spacing(12);

        let expanded_h = EXPANDED_CARD_BODY_HEIGHT
            + if sparkline.is_some() {
                EXPANDED_CARD_SPARKLINE_EXTRA
            } else {
                0.0
            };

        if let Some(slice) = sparkline {
            content = content.push(
                self.sparklines
                    .canvas_expanded(slice, display_data.card_color_alpha >= 0.0),
            );
        }

        container(
            content
                .push(
                    container(
                        column![
                            row![
                                text("Last Updated Price: ").size(crate::style::text_size::SMALL),
                                Space::new().width(Length::Fill).height(Length::Shrink),
                                text(display_data.mark_price_display.as_deref().unwrap_or("-"))
                            ],
                            row![
                                text("Daily Change: ").size(crate::style::text_size::SMALL),
                                Space::new().width(Length::Fill).height(Length::Shrink),
                                text(&display_data.daily_change_pct),
                            ],
                            row![
                                text("Daily Volume: ").size(crate::style::text_size::SMALL),
                                Space::new().width(Length::Fill).height(Length::Shrink),
                                text(&display_data.volume_display),
                            ],
                        ]
                        .spacing(2),
                    )
                    .style(|theme: &Theme| {
                        let palette = theme.extended_palette();
                        iced::widget::container::Style {
                            text_color: Some(palette.background.base.text.scale_alpha(0.9)),
                            ..Default::default()
                        }
                    }),
                )
                .push(
                    column![
                        init_content_btn(ContentKind::ShaderHeatmap, *ticker, 180.0),
                        init_content_btn(ContentKind::CandlestickChart, *ticker, 180.0),
                        init_content_btn(ContentKind::TimeAndSales, *ticker, 160.0),
                        init_content_btn(ContentKind::Ladder, *ticker, 160.0),
                    ]
                    .width(Length::Fill)
                    .spacing(2),
                ),
        )
        .height(Length::Fixed(expanded_h))
        .into()
    }
}

impl TickersTable {
    /// Compact table view with a denser layout and no sorting/filtering options.
    ///
    /// Sorting and filtering is still applied based on the main table's settings.
    /// Includes a separate section at the top for tickers used in the pane.
    pub fn view_compact_with<'a, M, FSelect, FSearch, FScroll>(
        &'a self,
        bounds: Size,
        search_query: &'a str,
        search_box_id: &'a iced::widget::Id,
        scroll_offset: AbsoluteOffset,
        on_select: FSelect,
        on_search: FSearch,
        on_scroll: FScroll,
        selected_tickers: Option<impl Iterator<Item = TickerInfo> + Clone>,
        base_ticker: Option<TickerInfo>,
    ) -> Element<'a, M>
    where
        M: 'a + Clone,
        FSelect: 'static + Copy + Fn(RowSelection) -> M,
        FSearch: 'static + Copy + Fn(String) -> M,
        FScroll: 'static + Copy + Fn(scrollable::Viewport) -> M,
    {
        let injected_q = search_query.to_uppercase();

        let selection_enabled = selected_tickers.is_some();

        let mut selected_set: FxHashSet<Ticker> = selected_tickers
            .clone()
            .map(|tickers| tickers.map(|info| info.ticker).collect())
            .unwrap_or_default();
        if let Some(bt) = base_ticker {
            selected_set.insert(bt.ticker);
        }

        let (fav_rows, rest_rows) = self.filtered_rows_compact(&injected_q, &selected_set);

        let base_ticker_id = base_ticker.map(|bt| bt.ticker);
        let selected_count = selected_tickers.clone().map_or(0, |tickers| {
            tickers
                .filter(|info| Some(info.ticker) != base_ticker_id)
                .count()
        }) + usize::from(base_ticker_id.is_some());

        let virtual_list = VirtualListConfig {
            row_height: COMPACT_ROW_HEIGHT,
            header_offset: self.header_offset_compact(selected_count),
            overscan: OVERSCAN_BUFFER as usize,
            gap: None,
            expanded: None,
        };
        let total_n = fav_rows.len() + rest_rows.len();
        let win = virtual_list.window(scroll_offset.y, bounds.height, total_n);

        let top_bar = self.compact_top_bar(search_query, search_box_id, on_search);
        let selected_section =
            self.compact_selected_section(base_ticker, selected_tickers, on_select, selected_count);

        let list = self.compact_virtual_list(
            &virtual_list,
            win,
            &fav_rows,
            &rest_rows,
            on_select,
            selection_enabled,
        );

        let mut content = column![top_bar]
            .spacing(8)
            .padding(padding::right(8))
            .width(Length::Fill);
        if let Some(sel) = selected_section {
            content = content
                .push(sel)
                .push(rule::horizontal(1.0).style(style::split_ruler));
        }
        content = content.push(list);

        scrollable::Scrollable::with_direction(
            content,
            scrollable::Direction::Vertical(
                scrollable::Scrollbar::new().width(8).scroller_width(6),
            ),
        )
        .on_scroll(on_scroll)
        .style(style::scroll_bar)
        .into()
    }

    fn compact_virtual_list<'a, M, FSelect>(
        &'a self,
        vcfg: &VirtualListConfig,
        win: VirtualWindow,
        fav_rows: &[&'a TickerRowData],
        rest_rows: &[&'a TickerRowData],
        on_select: FSelect,
        selection_enabled: bool,
    ) -> Element<'a, M>
    where
        M: 'a + Clone,
        FSelect: 'static + Copy + Fn(RowSelection) -> M,
    {
        let top_space = Space::new()
            .width(Length::Shrink)
            .height(Length::Fixed(win.top_space));
        let bottom_space = Space::new()
            .width(Length::Shrink)
            .height(Length::Fixed(win.bottom_space));

        let mut list = column![top_space].spacing(2);
        for idx in win.first..win.last {
            let VirtualItemIndex::Row(data_idx) = vcfg.virtual_to_item(idx) else {
                continue;
            };
            let row_ref = if data_idx < fav_rows.len() {
                fav_rows[data_idx]
            } else {
                rest_rows[data_idx - fav_rows.len()]
            };

            let label = self.label_with_suffix(row_ref.ticker);
            let info_opt: Option<TickerInfo> = self
                .metadata
                .tickers()
                .get(&row_ref.ticker)
                .cloned()
                .flatten();

            let (left_action, right_action) = if selection_enabled {
                (
                    info_opt.map(RowSelection::Switch),
                    Some(("Add", info_opt.map(RowSelection::Add))),
                )
            } else {
                (info_opt.map(RowSelection::Switch), None)
            };

            let row_el = Self::mini_ticker_card(
                row_ref.exchange,
                label,
                left_action,
                right_action,
                None,
                on_select,
            );

            list = list.push(row_el);
        }
        list = list.push(bottom_space);

        list.into()
    }

    fn compact_top_bar<'a, M, FSearch>(
        &'a self,
        search_query: &'a str,
        search_box_id: &'a iced::widget::Id,
        on_search: FSearch,
    ) -> Element<'a, M>
    where
        M: 'a + Clone,
        FSearch: 'static + Copy + Fn(String) -> M,
    {
        row![
            text_input("Search for a ticker...", search_query)
                .style(|theme, status| crate::style::validated_text_input(theme, status, true))
                .on_input(on_search)
                .id(search_box_id.clone())
                .align_x(Alignment::Start)
                .padding(6),
        ]
        .align_y(Alignment::Center)
        .spacing(4)
        .into()
    }

    fn compact_selected_section<'a, M, FSelect>(
        &'a self,
        base_ticker: Option<TickerInfo>,
        selected_tickers: Option<impl Iterator<Item = TickerInfo>>,
        on_select: FSelect,
        selected_count: usize,
    ) -> Option<Element<'a, M>>
    where
        M: 'a + Clone,
        FSelect: 'static + Copy + Fn(RowSelection) -> M,
    {
        let base_ticker_id = base_ticker.map(|bt| bt.ticker);
        if selected_count == 0 {
            return None;
        }

        let mut col = column![].spacing(2);

        if let Some(bt) = base_ticker {
            let label = self.label_with_suffix(bt.ticker);
            col = col.push(Self::mini_ticker_card(
                bt.ticker.exchange,
                label,
                None,
                None,
                None,
                on_select,
            ));
        }

        if let Some(selected_tickers) = selected_tickers {
            for info in selected_tickers.filter(|info| Some(info.ticker) != base_ticker_id) {
                let label = self.label_with_suffix(info.ticker);

                col = col.push(Self::mini_ticker_card(
                    info.ticker.exchange,
                    label,
                    Some(RowSelection::Switch(info)),
                    Some(("Remove", Some(RowSelection::Remove(info)))),
                    None,
                    on_select,
                ));
            }
        }

        Some(col.into())
    }

    fn label_with_suffix(&self, ticker: Ticker) -> String {
        let mut s = if let Some(dd) = self.display_cache.get(&ticker) {
            dd.display_ticker.clone()
        } else {
            let (s, _) = ticker.display_symbol_and_type();
            s
        };

        s.push_str(market_suffix(ticker.market_type()));
        s
    }

    fn filtered_rows_compact<'a>(
        &'a self,
        injected_q: &str,
        excluded: &FxHashSet<Ticker>,
    ) -> (Vec<&'a TickerRowData>, Vec<&'a TickerRowData>) {
        self.filtered_rows(injected_q, Some(excluded))
    }

    fn header_offset_compact(&self, selected_count: usize) -> f32 {
        const GAP: f32 = 8.0;
        const RULE_H: f32 = 1.0;

        let selected_block_height = if selected_count > 0 {
            let rows_h = (selected_count as f32) * COMPACT_ROW_HEIGHT;
            let gaps_h = ((selected_count.saturating_sub(1)) as f32) * 2.0;
            rows_h + gaps_h
        } else {
            0.0
        };

        TOP_BAR_HEIGHT
            + GAP
            + if selected_count > 0 {
                selected_block_height + RULE_H + (2.0 * GAP)
            } else {
                0.0
            }
    }

    fn mini_ticker_card<'a, M, FSelect>(
        exchange: Exchange,
        label: String,
        left_action: Option<RowSelection>,
        right_label_and_action: Option<(&'static str, Option<RowSelection>)>,
        chip_label: Option<&'static str>,
        on_select: FSelect,
    ) -> Element<'a, M>
    where
        M: 'a + Clone,
        FSelect: 'static + Copy + Fn(RowSelection) -> M,
    {
        let icon = icon_text(style::venue_icon(exchange.venue()), 12);

        let left_btn_base = button(
            row![icon, text(label)]
                .spacing(6)
                .align_y(alignment::Vertical::Center)
                .height(Length::Fill),
        )
        .style(|theme, status| style::button::transparent(theme, status, false))
        .width(Length::Fill)
        .height(Length::Fill);

        let left_btn = if let Some(sel) = left_action {
            left_btn_base.on_press(on_select(sel))
        } else {
            left_btn_base
        };

        let right_el: Option<Element<'a, M>> = right_label_and_action.map(|(lbl, action)| {
            let btn_base = button(
                row![text(lbl).size(crate::style::text_size::SMALL)]
                    .align_y(alignment::Vertical::Center)
                    .height(Length::Fill),
            )
            .style(|theme, status| style::button::transparent(theme, status, false))
            .height(Length::Fill);

            let btn = if let Some(act) = action {
                btn_base.on_press(on_select(act))
            } else {
                btn_base
            };

            btn.into()
        });

        let chip_el: Option<Element<'a, M>> = chip_label.map(|lbl| {
            container(text(lbl).size(crate::style::text_size::SMALL))
                .padding([2, 6])
                .style(style::dragger_row_container)
                .into()
        });

        let mut row_content = row![left_btn].align_y(alignment::Vertical::Center);

        if let Some(chip) = chip_el {
            row_content = row_content.push(chip);
        }
        if let Some(right) = right_el {
            row_content = row_content.push(iced::widget::rule::vertical(1.0));
            row_content = row_content.push(right);
        }

        container(row_content)
            .style(style::ticker_card)
            .height(Length::Fixed(COMPACT_ROW_HEIGHT))
            .width(Length::Fill)
            .into()
    }
}

#[derive(Clone, Copy, Debug)]
struct VirtualListConfig {
    row_height: f32,
    header_offset: f32,
    overscan: usize,
    /// Optional gap inserted at a specific virtual index (`usize`=idx), with a fixed height(`f32`).
    /// Used for the “favorites” separator in the full view. None for compact view.
    gap: Option<(usize, f32)>,
    /// Optional (virtual_index, height) for an expanded ticker card.
    expanded: Option<(usize, f32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VirtualItemIndex {
    Row(usize),
    Gap,
}

#[derive(Clone, Copy, Debug)]
struct VirtualWindow {
    first: usize,
    last: usize,
    visible_first: usize,
    visible_last: usize,
    top_space: f32,
    bottom_space: f32,
}

impl VirtualListConfig {
    fn virtual_count(&self, total_rows: usize) -> usize {
        total_rows + self.gap.map(|_| 1).unwrap_or(0)
    }

    fn item_height(&self, idx: usize) -> f32 {
        if let Some((gap_idx, gap_h)) = self.gap
            && idx == gap_idx
        {
            return gap_h;
        }
        if let Some((exp_idx, exp_h)) = self.expanded
            && idx == exp_idx
        {
            return exp_h;
        }
        self.row_height
    }

    fn total_height(&self, total_rows: usize) -> f32 {
        self.index_start_y(self.virtual_count(total_rows))
    }

    fn index_start_y(&self, idx: usize) -> f32 {
        let mut y = (idx as f32) * self.row_height;
        if let Some((gap_idx, gap_h)) = self.gap
            && idx > gap_idx
        {
            y += gap_h - self.row_height;
        }
        if let Some((exp_idx, exp_h)) = self.expanded
            && idx > exp_idx
        {
            y += exp_h - self.row_height;
        }
        y
    }

    fn pos_to_index(&self, y_abs: f32, vcount: usize) -> usize {
        let y = (y_abs - self.header_offset).max(0.0);
        let (mut lo, mut hi) = (0usize, vcount);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.index_start_y(mid + 1) <= y {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    fn virtual_to_item(&self, idx: usize) -> VirtualItemIndex {
        if let Some((gap_idx, _)) = self.gap {
            if idx == gap_idx {
                VirtualItemIndex::Gap
            } else if idx < gap_idx {
                VirtualItemIndex::Row(idx)
            } else {
                VirtualItemIndex::Row(idx - 1)
            }
        } else {
            VirtualItemIndex::Row(idx)
        }
    }

    fn window(&self, scroll_y: f32, viewport_h: f32, total_rows: usize) -> VirtualWindow {
        let vcount = self.virtual_count(total_rows);
        let scroll_y = scroll_y.max(0.0);
        let scroll_bottom = scroll_y + viewport_h;

        let raw_first = self.pos_to_index(scroll_y, vcount).min(vcount);
        let raw_last = (self.pos_to_index(scroll_bottom, vcount) + 1).min(vcount);

        let first = raw_first.saturating_sub(self.overscan);
        let last = (raw_last + self.overscan).min(vcount);

        let mut visible_first = None;
        let mut visible_last = 0usize;
        for idx in first..last {
            let item_top = self.header_offset + self.index_start_y(idx);
            let item_h = self.item_height(idx);
            let item_bottom = item_top + item_h;
            let overlap = (item_bottom.min(scroll_bottom) - item_top.max(scroll_y)).max(0.0);
            if overlap >= item_h * 0.5 {
                if visible_first.is_none() {
                    visible_first = Some(idx);
                }
                visible_last = idx + 1;
            }
        }
        let visible_first = visible_first.unwrap_or(0);

        let total_h = self.total_height(total_rows);
        let top_space = self.index_start_y(first);
        let bottom_space = (total_h - self.index_start_y(last)).max(0.0);

        VirtualWindow {
            first,
            last,
            visible_first,
            visible_last,
            top_space,
            bottom_space,
        }
    }
}

/// Small timer state for exchange-toggle debouncing.
#[derive(Debug)]
enum DebounceState {
    /// No debounce pending.
    Idle,
    /// Fetch is delayed until deadline.
    Waiting { deadline: Instant },
}

/// Tracks only the loading-dot animation; in-flight state lives in
/// [`MarketMetadata`], so fetch tracking has a single owner.
#[derive(Debug, Default)]
struct MetadataFetchState {
    loading_phase: u8,
}

impl MetadataFetchState {
    fn tick_loading_phase(&mut self, any_in_flight: bool) {
        if !any_in_flight {
            self.loading_phase = 0;
            return;
        }

        self.loading_phase = (self.loading_phase + 1) % 3;
    }

    fn loading_dots(&self) -> &'static str {
        match self.loading_phase {
            0 => ".",
            1 => "..",
            _ => "...",
        }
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

/// Keeps ticker-stats fetch behavior predictable and spam-safe.
///
/// - `debounce`: wait a short time after exchange toggles before fetching.
/// - `in_flight_venues`: exchanges currently being fetched (avoid duplicates).
/// - `last_started_at`: last fetch start times (enforce cooldown/rate-limit).
/// - `force_refresh_venues`: one-time cooldown bypass for first enable.
/// - `loading_phase`: simple frame counter for `.`, `..`, `...` indicator.
#[derive(Debug)]
struct StatsFetchState {
    debounce: DebounceState,
    in_flight_venues: FxHashSet<Venue>,
    last_started_at: FxHashMap<Venue, Instant>,
    force_refresh_venues: FxHashSet<Venue>,
    loading_phase: u8,
}

impl Default for StatsFetchState {
    fn default() -> Self {
        Self {
            debounce: DebounceState::Idle,
            in_flight_venues: FxHashSet::default(),
            last_started_at: FxHashMap::default(),
            force_refresh_venues: FxHashSet::default(),
            loading_phase: 0,
        }
    }
}

impl StatsFetchState {
    /// Called when user enables an exchange filter.
    /// Starts/restarts debounce and marks first-time venues for one immediate refresh.
    fn on_exchange_enabled(&mut self, venue: Venue, now: Instant) {
        // Allow one cooldown bypass when enabling a venue for the first time in-session.
        if !self.last_started_at.contains_key(&venue) {
            self.force_refresh_venues.insert(venue);
        }

        self.debounce = DebounceState::Waiting {
            deadline: now + Duration::from_millis(EXCHANGE_TOGGLE_DEBOUNCE_MS),
        };
    }

    fn on_exchange_disabled(&mut self, venue: Venue) {
        self.force_refresh_venues.remove(&venue);
    }

    /// Returns true when the pending debounce delay has elapsed.
    fn debounce_is_ready(&self, now: Instant) -> bool {
        matches!(self.debounce, DebounceState::Waiting { deadline } if now >= deadline)
    }

    /// Clears pending debounce after a debounced fetch attempt.
    fn clear_debounce(&mut self) {
        self.debounce = DebounceState::Idle;
    }

    /// Picks venues that are allowed to fetch now and marks them as started/in-flight.
    fn schedule_venues(
        &mut self,
        venues: FxHashSet<Venue>,
        now: Instant,
        min_interval: Duration,
    ) -> Vec<Venue> {
        let mut scheduled = Vec::new();

        for venue in venues.into_iter() {
            if self.in_flight_venues.contains(&venue) {
                continue;
            }

            let force_refresh = self.force_refresh_venues.contains(&venue);
            let within_cooldown = self
                .last_started_at
                .get(&venue)
                .is_some_and(|last| now.duration_since(*last) < min_interval);

            if within_cooldown && !force_refresh {
                continue;
            }

            scheduled.push(venue);
        }

        for venue in scheduled.iter().copied() {
            self.in_flight_venues.insert(venue);
            self.last_started_at.insert(venue, now);
            self.force_refresh_venues.remove(&venue);
        }

        scheduled
    }

    /// Marks a venue request as completed and returns true when no fetches are in-flight.
    fn complete_venue(&mut self, venue: Venue) -> bool {
        self.in_flight_venues.remove(&venue);
        let empty = self.in_flight_venues.is_empty();
        if empty {
            self.loading_phase = 0;
        }
        empty
    }

    /// Returns true when this venue currently has a running stats fetch.
    fn is_in_flight(&self, venue: Venue) -> bool {
        self.in_flight_venues.contains(&venue)
    }

    /// Advances loading animation while any venue is in-flight.
    fn tick_loading_phase(&mut self) {
        if self.in_flight_venues.is_empty() {
            self.loading_phase = 0;
            return;
        }

        self.loading_phase = (self.loading_phase + 1) % 3;
    }

    /// Returns loading indicator frame: `.`, `..`, `...`.
    fn loading_dots(&self) -> &'static str {
        match self.loading_phase {
            0 => ".",
            1 => "..",
            _ => "...",
        }
    }
}
