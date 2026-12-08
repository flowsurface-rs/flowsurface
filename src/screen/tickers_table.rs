mod fetch;
mod layout;
mod sparklines;

use self::fetch::{
    ACTIVE_UPDATE_INTERVAL, EXCHANGE_TOGGLE_DEBOUNCE_TICK_MS, INACTIVE_UPDATE_INTERVAL, VenueFeeds,
    VenueStatus, available_markets,
};
use self::layout::{
    CARD_SPACING, COMPACT_ROW_HEIGHT, COMPACT_ROW_SPACING, CONTENT_SPACING,
    DEFAULT_VIEWPORT_HEIGHT, EXCHANGE_FILTER_PADDING, EXCHANGE_FILTER_SPACING,
    FAVORITES_SEPARATOR_PAD, ListLayout, RULE_HEIGHT, SORT_AND_FILTER_HEIGHT,
    SORT_FILTER_BTN_HEIGHT, SORT_FILTER_SPACING, SORT_FILTER_SUMMARY_HEIGHT,
    TICKER_CARD_BODY_HEIGHT, TOP_BAR_HEIGHT, VirtualItemIndex, VirtualListConfig, VirtualWindow,
};
use self::sparklines::{SparklineSlice, SparklineStore};
use crate::{
    modal::pane::mini_tickers_list::RowSelection,
    style::{self, Icon, icon_text},
    widget::tooltip_with_delay,
};
use data::{
    MarketMetadata, MetadataSource,
    layout::pane::ContentKind,
    tickers_table::{
        FilteredRows, FormattedPrice, PriceChange, Settings, SortOptions, TickerCatalog,
        TickerDisplayData, market_suffix,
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
        sensor, space, text, text_input,
    },
};
use rustc_hash::FxHashSet;
use std::{collections::HashMap, time::Duration};

const EXCHANGE_UNAVAILABLE_TOOLTIP: &str = "Metadata unavailable.\nCheck logs for details.";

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
    ViewportResized(f32),
    ToggleMarketFilter(MarketKind),
    ToggleExchangeFilter(Venue),
    DebounceExchangeFetchTick,
    ToggleTable,
    ToggleFavorites,
    FetchStats,
    /// Venue metadata tagged with its origin. Network results always apply;
    /// cache seeds carry an on-disk freshness stamp and apply only if nothing
    /// newer has landed (stale seeds serve immediately until refreshed).
    UpdateMetadata(Venue, HashMap<Ticker, Option<TickerInfo>>, MetadataSource),
    UpdateStats(Venue, HashMap<Ticker, TickerStats>),
    RetryMetadataFetch(Venue),
    MetadataFetchFailed(Venue, data::InternalError),
    StatsFetchFailed(Venue, data::InternalError),
    Sparklines(sparklines::Message),
}

pub struct TickersTable {
    feeds: VenueFeeds,
    catalog: TickerCatalog,
    layout: ListLayout,
    is_shown: bool,
    sparklines: SparklineStore,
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
        metadata: MarketMetadata,
        api_http: reqwest::Client,
    ) -> (Self, Task<Message>) {
        let mut feeds = VenueFeeds::new(handles, metadata);
        let mut startup_tasks =
            feeds.start_metadata_fetches(settings.selected_exchanges.iter().copied());

        let mut table = Self {
            feeds,
            catalog: TickerCatalog::new(settings),
            layout: ListLayout::default(),
            is_shown: false,
            sparklines: SparklineStore::new(api_http),
        };

        if let Some(task) = table.fetch_stale_sparklines() {
            startup_tasks.push(task);
        }

        (table, Task::batch(startup_tasks))
    }

    pub fn is_shown(&self) -> bool {
        self.is_shown
    }

    pub fn metadata(&self) -> &MarketMetadata {
        self.feeds.metadata()
    }

    pub fn metadata_mut(&mut self) -> &mut MarketMetadata {
        self.feeds.metadata_mut()
    }

    pub fn settings(&self) -> Settings {
        self.catalog.preferences().to_settings()
    }

    pub fn show_sparklines(&self) -> bool {
        self.catalog.preferences().show_sparklines()
    }

    pub fn set_show_sparklines(&mut self, enabled: bool) -> Option<Task<Message>> {
        self.catalog.set_show_sparklines(enabled);
        if enabled {
            let task = self.fetch_stale_sparklines();
            self.sync_visible_sparkline_scale();
            task
        } else {
            self.sparklines.clear();
            None
        }
    }

    pub fn update(&mut self, message: Message) -> Option<Action> {
        let should_sync = !matches!(message, Message::DebounceExchangeFetchTick);
        let action = self.apply(message);
        if should_sync {
            self.sync_visible_sparkline_scale();
        }
        action
    }

    fn apply(&mut self, message: Message) -> Option<Action> {
        match message {
            Message::UpdateSearchQuery(query) => {
                self.catalog.set_search_query(&query);
            }
            Message::ChangeSortOption(option) => {
                self.catalog.cycle_sort(option);
            }
            Message::ShowSortingOptions => {
                self.layout.toggle_sort_options();
            }
            Message::ExpandTickerCard(is_ticker) => {
                self.set_expanded(is_ticker);
            }
            Message::FavoriteTicker(ticker) => {
                self.catalog.toggle_favorite(ticker);
            }
            Message::Scrolled(viewport) => {
                self.layout.scrolled(viewport);
            }
            Message::ViewportResized(height) => {
                self.layout.set_viewport_height(height);
            }
            Message::ToggleMarketFilter(market) => {
                if self.catalog.toggle_market(market)
                    && let Some(task) = self.fetch_stale_sparklines()
                {
                    return Some(Action::Fetch(task));
                }
            }
            Message::ToggleExchangeFilter(exch) => {
                if !self.feeds.is_available(exch) {
                    return None;
                }

                let was_selected = self.catalog.preferences().is_exchange_selected(&exch);

                if was_selected {
                    self.catalog.deselect_exchange(exch);
                    self.feeds.exchange_disabled(exch);
                } else {
                    self.catalog.select_exchange(exch);

                    let mut tasks = Vec::new();
                    if let Some(task) = self.fetch_stale_sparklines() {
                        tasks.push(task);
                    }

                    if let Some(task) = self.feeds.fetch_metadata_if_needed(exch) {
                        tasks.push(task);
                    }

                    if !tasks.is_empty() {
                        return Some(Action::Fetch(Task::batch(tasks)));
                    }
                }
            }
            Message::DebounceExchangeFetchTick => {
                self.feeds.tick_loading();

                if !self.feeds.debounce_ready_take() {
                    return None;
                }

                if let Some(task) = self.selected_stats_fetch_task() {
                    return Some(Action::Fetch(task));
                }
            }
            Message::ToggleFavorites => {
                self.catalog.toggle_show_favorites();
            }
            Message::TickerSelected(ticker, content) => {
                if let Some(ticker_info) = self.feeds.metadata().ticker_info(&ticker) {
                    return Some(Action::TickerSelected(ticker_info, content));
                } else {
                    log::warn!(
                        "Ticker info not found for {ticker:?} on {:?}",
                        ticker.exchange
                    );
                }
            }
            Message::ToggleTable => {
                if self.is_shown {
                    self.hide();
                } else {
                    self.is_shown = true;
                    self.catalog.reset_price_flash(self.feeds.metadata());

                    if let Some(task) = self.fetch_stale_sparklines() {
                        return Some(Action::Fetch(Task::batch([
                            iced::widget::operation::focus("full_ticker_search_box"),
                            task,
                        ])));
                    }

                    return Some(Action::FocusWidget("full_ticker_search_box".into()));
                }
            }
            Message::FetchStats => {
                if let Some(task) = self.selected_stats_fetch_task() {
                    return Some(Action::Fetch(task));
                }
            }
            Message::RetryMetadataFetch(venue) => {
                if let Some(task) = self.feeds.retry(venue) {
                    self.catalog.select_exchange(venue);
                    return Some(Action::Fetch(task));
                }
            }
            Message::UpdateStats(venue, stats) => {
                let can_sort = self.feeds.complete_stats(venue);
                for ticker in
                    self.catalog
                        .ingest_stats(venue, stats, self.feeds.metadata(), can_sort)
                {
                    self.sparklines
                        .clear_ticker_cache(&ticker, self.layout.expanded() == Some(ticker));
                }
            }
            Message::StatsFetchFailed(venue, err) => {
                let can_sort = self.feeds.complete_stats(venue);

                if can_sort {
                    self.catalog.sort_rows();
                }

                return Some(Action::ErrorOccurred(err));
            }
            Message::UpdateMetadata(venue, info, source) => {
                self.feeds.ingest_metadata(venue, &info, source);

                if self.catalog.preferences().is_exchange_selected(&venue) {
                    let venues = std::iter::once(venue).collect::<FxHashSet<_>>();
                    let mut tasks = Vec::new();
                    if let Some(task) = self.feeds.stats_task(venues) {
                        tasks.push(task);
                    }
                    if let Some(task) = self.fetch_stale_sparklines() {
                        tasks.push(task);
                    }
                    if !tasks.is_empty() {
                        return Some(Action::Fetch(Task::batch(tasks)));
                    }
                }
            }
            Message::MetadataFetchFailed(venue, err) => {
                if self.feeds.metadata_failed(venue, &err) {
                    return Some(Action::ErrorOccurred(err));
                }
            }
            Message::Sparklines(msg) => {
                if !self.catalog.preferences().show_sparklines() {
                    return None;
                }
                let selected = self.sparkline_targets();
                if let Some(task) = self.sparklines.update(msg, selected) {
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

        let mut subs = vec![stats_fetch];
        if self.feeds.needs_tick() {
            let debounce_tick =
                iced::time::every(Duration::from_millis(EXCHANGE_TOGGLE_DEBOUNCE_TICK_MS))
                    .map(|_| Message::DebounceExchangeFetchTick);
            subs.push(debounce_tick);
        }
        if self.is_shown && self.catalog.preferences().show_sparklines() {
            subs.push(SparklineStore::subscription().map(Message::Sparklines));
        }

        Subscription::batch(subs)
    }

    fn active_venues(&self) -> impl Iterator<Item = Venue> + '_ {
        self.catalog
            .preferences()
            .selected_exchanges()
            .iter()
            .copied()
            .filter(|venue| self.feeds.is_available(*venue))
    }

    fn sparkline_targets(&self) -> Vec<(Venue, MarketKind)> {
        self.active_venues()
            .flat_map(|venue| {
                available_markets(venue)
                    .iter()
                    .copied()
                    .filter(|market| self.catalog.preferences().is_market_selected(market))
                    .map(move |market| (venue, market))
            })
            .collect()
    }

    fn fetch_stale_sparklines(&mut self) -> Option<Task<Message>> {
        if !self.catalog.preferences().show_sparklines() {
            return None;
        }
        let targets = self.sparkline_targets();
        self.sparklines
            .fetch_stale(targets)
            .map(|task| task.map(Message::Sparklines))
    }

    pub fn theme_updated(&mut self) {
        self.sparklines.invalidate_caches();
    }

    fn set_expanded(&mut self, ticker: Option<Ticker>) -> bool {
        if self.layout.expand(ticker) {
            self.sparklines.clear_expanded_cache();
            true
        } else {
            false
        }
    }

    fn hide(&mut self) {
        self.is_shown = false;
        self.sparklines.evict_caches();
    }

    pub fn collapse_or_hide(&mut self) -> bool {
        if self.set_expanded(None) {
            self.sync_visible_sparkline_scale();
            true
        } else if self.is_shown {
            self.hide();
            true
        } else {
            false
        }
    }

    fn virtual_window(
        &self,
        filtered: &FilteredRows<'_>,
        viewport_h: f32,
        now_secs: u64,
    ) -> (VirtualListConfig, VirtualWindow) {
        let vcfg = self.layout.virtual_list(
            filtered,
            self.catalog.preferences().show_favorites(),
            |ticker| self.sparklines.visible_slice(ticker, now_secs).is_some(),
        );
        let win = vcfg.window(self.layout.scroll_y(), viewport_h, filtered.len());
        (vcfg, win)
    }

    fn sync_visible_sparkline_scale(&mut self) {
        if !self.is_shown || !self.catalog.preferences().show_sparklines() {
            return;
        }

        self.sparklines.sync_time_buckets();

        let (new_max, window_tickers) = {
            let filtered = self.catalog.filtered();
            let now_secs = self.sparklines.now_secs();
            let viewport_h = self
                .layout
                .viewport_height()
                .unwrap_or(DEFAULT_VIEWPORT_HEIGHT);
            let (vcfg, win) = self.virtual_window(&filtered, viewport_h, now_secs);

            let window_tickers = (win.first..win.last)
                .filter_map(|idx| match vcfg.virtual_to_item(idx) {
                    VirtualItemIndex::Row(data_idx) => Some(filtered.get(data_idx).ticker),
                    VirtualItemIndex::Gap => None,
                })
                .collect::<Vec<_>>();

            let expanded = self.layout.expanded();
            let max_rel_range = (win.visible_first..win.visible_last)
                .filter_map(|idx| match vcfg.virtual_to_item(idx) {
                    VirtualItemIndex::Row(data_idx) => {
                        let ticker = &filtered.get(data_idx).ticker;
                        if expanded == Some(*ticker) {
                            return None;
                        }
                        self.sparklines
                            .visible_slice(ticker, now_secs)
                            .map(|s| s.rel_range)
                    }
                    VirtualItemIndex::Gap => None,
                })
                .fold(0.0_f32, f32::max);

            (max_rel_range, window_tickers)
        };

        self.sparklines
            .sync_visible_window(&window_tickers, new_max);
    }

    pub fn is_metadata_loading(&self) -> bool {
        self.feeds.metadata().any_in_flight()
    }

    /// The most recent metadata freshness stamp across the selected venues.
    pub fn last_metadata_update(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        self.feeds
            .metadata()
            .latest_update_for(self.catalog.preferences().selected_exchanges())
    }

    /// Refetch metadata for all selected venues now, bypassing the cache.
    /// Venues already being fetched are skipped; results merge in and stamp
    /// freshness, so the on-disk cache is refreshed on shutdown.
    pub fn force_refresh_metadata(&mut self) -> Option<Task<Message>> {
        self.feeds
            .force_refresh(self.catalog.preferences().selected_exchanges())
    }

    fn selected_stats_fetch_task(&mut self) -> Option<Task<Message>> {
        let active: FxHashSet<Venue> = self.active_venues().collect();
        let selected_venues = self
            .feeds
            .metadata()
            .tickers()
            .keys()
            .map(|t| t.exchange.venue())
            .filter(|venue| active.contains(venue))
            .collect::<FxHashSet<_>>();

        self.feeds.stats_task(selected_venues)
    }
}

impl TickersTable {
    /// Full table view with search, sorting, and filtering options.
    pub fn view(&self, bounds: Size) -> Element<'_, Message> {
        let filtered = self.catalog.filtered();
        let prefs = self.catalog.preferences();
        let fav_n = filtered.favorites_len();
        let total_rows = filtered.len();
        let has_any_favorites = prefs.has_favorites();

        let top_bar = self.top_bar();
        let sort_and_filter = self.sort_and_filter_col(total_rows);

        let sep_block_height = ListLayout::separator_height(prefs.show_favorites(), fav_n);
        let now_secs = self.sparklines.now_secs();
        let viewport_h = self.layout.viewport_height().unwrap_or(bounds.height);
        let (virtual_list_cfg, win) = self.virtual_window(&filtered, viewport_h, now_secs);

        let list = self.virtual_list(
            &virtual_list_cfg,
            win,
            &filtered,
            sep_block_height,
            has_any_favorites,
            now_secs,
        );

        let mut content = column![top_bar]
            .spacing(CONTENT_SPACING)
            .padding(padding::right(8))
            .width(Length::Fill);

        if self.layout.show_sort_options() {
            content = content.push(sort_and_filter);
        }
        content = content.push(list);

        let scroll = scrollable::Scrollable::with_direction(
            content,
            scrollable::Direction::Vertical(
                scrollable::Scrollbar::new().width(8).scroller_width(6),
            ),
        )
        .on_scroll(Message::Scrolled)
        .style(style::scroll_bar);

        sensor(scroll)
            .on_show(|size| Message::ViewportResized(size.height))
            .on_resize(|size| Message::ViewportResized(size.height))
            .into()
    }

    fn virtual_list<'a>(
        &'a self,
        vcfg: &VirtualListConfig,
        win: VirtualWindow,
        filtered: &FilteredRows<'a>,
        sep_block_height: f32,
        has_any_favorites: bool,
        now_secs: u64,
    ) -> Element<'a, Message> {
        let fav_n = filtered.favorites_len();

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
                    let row_ref = filtered.get(data_idx);
                    if let Some(display_data) = self.catalog.display(&row_ref.ticker) {
                        cards = cards.push(self.ticker_card_container(
                            &row_ref.ticker,
                            display_data,
                            now_secs,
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
        let selected = self.catalog.preferences().is_market_selected(&market);

        button(text(label).center())
            .padding(padding::horizontal(10))
            .on_press(Message::ToggleMarketFilter(market))
            .style(move |theme, status| style::button::transparent(theme, status, selected))
    }

    fn exchange_filter_btn<'a>(&'a self, venue: Venue) -> Element<'a, Message> {
        let status = self.feeds.venue_status(venue);
        let selected = self.catalog.preferences().is_exchange_selected(&venue);

        let mut content = row![
            icon_text(style::venue_icon(venue), 12).align_x(Alignment::Center),
            text(venue.to_string()),
        ]
        .spacing(4)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_y(Vertical::Center);

        match status {
            VenueStatus::Loading(dots)
            | VenueStatus::Unavailable {
                retrying: Some(dots),
            } => {
                content = content.push(text(dots));
            }
            VenueStatus::Unavailable { retrying: None } => {
                let unavailable_mark = text("!").style(move |theme: &Theme| {
                    let palette = theme.extended_palette();
                    iced::widget::text::Style {
                        color: Some(palette.danger.base.color),
                    }
                });
                content = content.push(unavailable_mark);
            }
            VenueStatus::Ready => {}
        }

        let unavailable = matches!(status, VenueStatus::Unavailable { .. });
        if selected && !unavailable {
            content = content
                .push(space::horizontal())
                .push(container(icon_text(Icon::Checkmark, 12)));
        }

        let btn = button(content)
            .padding(padding::horizontal(10))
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
            unavailable.then_some(EXCHANGE_UNAVAILABLE_TOOLTIP),
            iced::widget::tooltip::Position::Top,
            Duration::from_millis(250),
        );

        let row_content: Element<'a, Message> = match status {
            VenueStatus::Unavailable { retrying } => {
                let retry_btn = button(
                    text("Retry")
                        .align_x(Horizontal::Center)
                        .align_y(Vertical::Center)
                        .height(Length::Fill),
                )
                .padding(padding::horizontal(10))
                .height(Length::Fixed(SORT_FILTER_BTN_HEIGHT))
                .style(move |theme, status| style::button::bordered_toggle(theme, status, false));

                let retry_btn = if retrying.is_some() {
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
            }
            _ => btn_with_tooltip,
        };

        container(row_content)
            .padding(EXCHANGE_FILTER_PADDING)
            .style(style::dragger_row_container)
            .into()
    }

    fn favorites_block_separator<'a>(
        fav_n: usize,
        sep_block_height: f32,
        has_any_favorites: bool,
    ) -> Element<'a, Message> {
        if fav_n == 0 {
            let hint = if has_any_favorites {
                "No favorited tickers match filters"
            } else {
                "Favorited tickers will appear here"
            };
            container(
                column![
                    container(
                        text(hint)
                            .size(crate::style::text_size::SMALL)
                            .wrapping(iced::widget::text::Wrapping::None)
                            .align_x(Horizontal::Center),
                    )
                    .height(Length::Fixed(SORT_FILTER_SUMMARY_HEIGHT))
                    .align_y(Vertical::Center),
                    rule::horizontal(RULE_HEIGHT).style(style::split_ruler),
                ]
                .spacing(SORT_FILTER_SPACING)
                .align_x(Horizontal::Center)
                .width(Length::Fill),
            )
            .width(Length::Fill)
            .height(Length::Fixed(sep_block_height))
            .padding(padding::bottom(FAVORITES_SEPARATOR_PAD))
            .into()
        } else {
            container(rule::horizontal(RULE_HEIGHT).style(style::split_ruler))
                .width(Length::Fill)
                .height(Length::Fixed(sep_block_height))
                .align_y(Vertical::Center)
                .into()
        }
    }

    fn sort_and_filter_col(&self, total: usize) -> Element<'_, Message> {
        let current_sort = self.catalog.preferences().sort();
        let volume_sort_button = self.sort_btn("Volume", SortOptions::VolumeAsc);
        let volume_sort = volume_sort_button.style(move |theme, status| {
            style::button::transparent(
                theme,
                status,
                matches!(
                    current_sort,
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
                    current_sort,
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

        let summary = container(
            text(if total == 0 {
                "No tickers match filters".to_string()
            } else {
                let ticker_str = if total == 1 { "ticker" } else { "tickers" };
                format!("Listing {} {}", total, ticker_str)
            })
            .wrapping(iced::widget::text::Wrapping::None)
            .align_x(Alignment::Center),
        )
        .height(Length::Fixed(SORT_FILTER_SUMMARY_HEIGHT))
        .align_y(Vertical::Center);

        container(
            column![
                rule::horizontal(RULE_HEIGHT).style(style::split_ruler),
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
                rule::horizontal(RULE_HEIGHT).style(style::split_ruler),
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
                rule::horizontal(RULE_HEIGHT).style(style::split_ruler),
                exchange_filters,
                rule::horizontal(RULE_HEIGHT).style(style::split_ruler),
                summary,
                rule::horizontal(RULE_HEIGHT).style(style::split_ruler),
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
            _ => (sort_option, sort_option),
        };

        button(
            row![
                text(label),
                icon_text(
                    if self.catalog.preferences().sort() == desc_variant {
                        Icon::SortDesc
                    } else {
                        Icon::SortAsc
                    },
                    14
                )
            ]
            .spacing(4)
            .height(Length::Fill)
            .align_y(Vertical::Center),
        )
        .padding(padding::horizontal(10))
        .on_press(Message::ChangeSortOption(asc_variant))
    }

    fn top_bar(&self) -> Element<'_, Message> {
        row![
            text_input("Search for a ticker...", self.catalog.search_query())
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
                self.layout.show_sort_options()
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
                style::button::transparent(
                    theme,
                    status,
                    self.catalog.preferences().show_favorites(),
                )
            })
        ]
        .align_y(Vertical::Center)
        .spacing(4)
        .height(Length::Fixed(TOP_BAR_HEIGHT))
        .into()
    }

    fn ticker_card_container<'a>(
        &'a self,
        ticker: &'a Ticker,
        display_data: &'a TickerDisplayData,
        now_secs: u64,
    ) -> Element<'a, Message> {
        let sparkline = self.sparklines.visible_slice(ticker, now_secs);
        if self.layout.expanded() == Some(*ticker) {
            return container(self.expanded_ticker_card(
                ticker,
                display_data,
                self.catalog.preferences().is_favorite(ticker),
                sparkline,
            ))
            .style(style::ticker_card)
            .into();
        }
        self.ticker_card(ticker, display_data, sparkline)
    }

    fn ticker_card<'a>(
        &'a self,
        ticker: &Ticker,
        display_data: &'a TickerDisplayData,
        sparkline: Option<SparklineSlice<'a>>,
    ) -> Element<'a, Message> {
        let color_column = container(column![])
            .height(Length::Fill)
            .width(Length::Fixed(2.0))
            .style(move |theme| style::ticker_card_bar(theme, display_data.card_color_alpha));

        let price_display = match display_data.mark_price.as_ref().map(FormattedPrice::parts) {
            Some((unchanged_part, Some((changed_part, direction)))) => row![
                text(unchanged_part),
                text(changed_part).style(move |theme: &Theme| {
                    let palette = theme.extended_palette();
                    iced::widget::text::Style {
                        color: Some(match direction {
                            PriceChange::Increased => palette.success.base.color,
                            PriceChange::Decreased => palette.danger.base.color,
                        }),
                    }
                })
            ],
            Some((unchanged_part, None)) => row![text(unchanged_part)],
            None => row![text("-")],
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
        .height(Length::Fill)
        .into();

        let body_content: Element<'a, Message> = match sparkline {
            Some(slice) => self.sparklines.with_bg_sparkline(
                ticker,
                slice,
                display_data.is_positive(),
                text_content,
            ),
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
        let (ticker_str, _) = ticker.display_symbol_and_type();
        let exchange_icon = style::venue_icon(ticker.exchange.venue());

        let init_content_btn = |content: ContentKind, ticker: Ticker, width: f32| {
            let label = content.to_string();
            button(text(label).align_x(Horizontal::Center))
                .on_press(Message::TickerSelected(ticker, Some(content)))
                .width(Length::Fixed(width))
        };

        let header_btn = button(
            container(
                column![
                    row![
                        icon_text(exchange_icon, 11),
                        text(ticker.exchange.to_string())
                            .size(style::text_size::SMALL)
                            .wrapping(iced::widget::text::Wrapping::None)
                            .style(|theme: &Theme| iced::widget::text::Style {
                                color: Some(
                                    theme
                                        .extended_palette()
                                        .background
                                        .base
                                        .text
                                        .scale_alpha(0.65),
                                ),
                            }),
                    ]
                    .spacing(4)
                    .align_y(Vertical::Center),
                    text(ticker_str).wrapping(iced::widget::text::Wrapping::None),
                ]
                .spacing(2),
            )
            .center_y(Length::Fill),
        )
        .padding([4, 8])
        .width(Length::Fill)
        .height(Length::Fill)
        .on_press(Message::ExpandTickerCard(None))
        .style(move |theme, status| style::button::transparent(theme, status, false));

        let star_btn = button(
            container(if is_fav {
                icon_text(Icon::StarFilled, 13)
            } else {
                icon_text(Icon::Star, 13)
            })
            .center_x(Length::Fill)
            .center_y(Length::Fill),
        )
        .padding([4, 8])
        .width(Length::Fixed(34.0))
        .height(Length::Fill)
        .on_press(Message::FavoriteTicker(*ticker))
        .style(move |theme, status| style::button::transparent(theme, status, false));

        let header_row = container(
            row![header_btn, star_btn]
                .spacing(4)
                .height(Length::Fixed(40.0)),
        )
        .padding(padding::top(8).left(8).right(8));

        let expanded_h = ListLayout::expanded_card_height(sparkline.is_some());

        let mut body = column![]
            .padding(padding::top(6).right(16).left(16).bottom(12))
            .spacing(8);

        if let Some(slice) = sparkline {
            body = body.push(
                self.sparklines
                    .canvas_expanded(slice, display_data.is_positive()),
            );
        }

        let stat_value = |val: &'a str| {
            text(val)
                .size(style::text_size::SMALL)
                .style(|theme: &Theme| iced::widget::text::Style {
                    color: Some(
                        theme
                            .extended_palette()
                            .background
                            .base
                            .text
                            .scale_alpha(0.9),
                    ),
                })
        };

        body = body
            .push(
                container(
                    column![
                        row![
                            text("Price").size(style::text_size::SMALL),
                            Space::new().width(Length::Fill).height(Length::Shrink),
                            stat_value(
                                display_data
                                    .mark_price
                                    .as_ref()
                                    .map_or("-", FormattedPrice::as_str),
                            ),
                        ],
                        row![
                            text("24h Change").size(style::text_size::SMALL),
                            Space::new().width(Length::Fill).height(Length::Shrink),
                            stat_value(&display_data.daily_change_pct),
                        ],
                        row![
                            text("24h Volume").size(style::text_size::SMALL),
                            Space::new().width(Length::Fill).height(Length::Shrink),
                            stat_value(&display_data.volume_display),
                        ],
                    ]
                    .spacing(2),
                )
                .style(|theme: &Theme| {
                    let palette = theme.extended_palette();
                    iced::widget::container::Style {
                        text_color: Some(palette.background.base.text.scale_alpha(0.65)),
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
            );

        container(column![header_row, body])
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

        let compact = self.catalog.filter_with(&injected_q, Some(&selected_set));
        let filtered = compact.as_rows(self.catalog.rows_slice());

        let base_ticker_id = base_ticker.map(|bt| bt.ticker);
        let selected_count = selected_tickers.clone().map_or(0, |tickers| {
            tickers
                .filter(|info| Some(info.ticker) != base_ticker_id)
                .count()
        }) + usize::from(base_ticker_id.is_some());

        let virtual_list = VirtualListConfig::compact(selected_count);
        let win = virtual_list.window(scroll_offset.y, bounds.height, filtered.len());

        let top_bar = Self::compact_top_bar(search_query, search_box_id, on_search);
        let selected_section =
            self.compact_selected_section(base_ticker, selected_tickers, on_select, selected_count);

        let list =
            self.compact_virtual_list(&virtual_list, win, &filtered, on_select, selection_enabled);

        let mut content = column![top_bar]
            .spacing(CONTENT_SPACING)
            .padding(padding::right(8))
            .width(Length::Fill);
        if let Some(sel) = selected_section {
            content = content
                .push(sel)
                .push(rule::horizontal(RULE_HEIGHT).style(style::split_ruler));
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
        filtered: &FilteredRows<'_>,
        on_select: FSelect,
        selection_enabled: bool,
    ) -> Element<'a, M>
    where
        M: 'a + Clone,
        FSelect: 'static + Copy + Fn(RowSelection) -> M,
    {
        let mut list = column![].spacing(COMPACT_ROW_SPACING);
        if win.top_space > 0.0 {
            list = list.push(Space::new().width(Length::Shrink).height(Length::Fixed(
                (win.top_space - COMPACT_ROW_SPACING).max(0.0),
            )));
        }
        for idx in win.first..win.last {
            let VirtualItemIndex::Row(data_idx) = vcfg.virtual_to_item(idx) else {
                continue;
            };
            let row_ref = filtered.get(data_idx);

            let label = self.label_with_suffix(row_ref.ticker);
            let info_opt = self.feeds.metadata().ticker_info(&row_ref.ticker);

            let (left_action, right_action) = if selection_enabled {
                (
                    info_opt.map(RowSelection::Switch),
                    Some(("Add", info_opt.map(RowSelection::Add))),
                )
            } else {
                (info_opt.map(RowSelection::Switch), None)
            };

            let row_el = Self::mini_ticker_card(
                row_ref.ticker.exchange,
                label,
                left_action,
                right_action,
                on_select,
            );

            list = list.push(row_el);
        }
        if win.bottom_space > 0.0 {
            list = list.push(Space::new().width(Length::Shrink).height(Length::Fixed(
                (win.bottom_space - COMPACT_ROW_SPACING).max(0.0),
            )));
        }

        list.into()
    }

    fn compact_top_bar<'a, M, FSearch>(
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
                    on_select,
                ));
            }
        }

        Some(col.into())
    }

    fn label_with_suffix(&self, ticker: Ticker) -> String {
        let mut s = if let Some(dd) = self.catalog.display(&ticker) {
            dd.display_ticker.clone()
        } else {
            let (s, _) = ticker.display_symbol_and_type();
            s
        };

        s.push_str(market_suffix(ticker.market_type()));
        s
    }

    fn mini_ticker_card<'a, M, FSelect>(
        exchange: Exchange,
        label: String,
        left_action: Option<RowSelection>,
        right_label_and_action: Option<(&'static str, Option<RowSelection>)>,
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

        let mut row_content = row![left_btn].align_y(alignment::Vertical::Center);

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
