use crate::MarketMetadata;
use exchange::{
    Ticker, TickerStats,
    adapter::{MarketKind, Venue},
    unit::{MinTicksize, price::Price},
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::HashMap};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Settings {
    pub favorited_tickers: Vec<Ticker>,
    pub show_favorites: bool,
    pub selected_sort_option: SortOptions,
    pub selected_exchanges: Vec<Venue>,
    pub selected_markets: Vec<MarketKind>,
    #[serde(default)]
    pub show_sparklines: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            favorited_tickers: vec![],
            show_favorites: false,
            selected_sort_option: SortOptions::VolumeDesc,
            selected_exchanges: Venue::ALL.to_vec(),
            selected_markets: MarketKind::ALL.into_iter().collect(),
            show_sparklines: false,
        }
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub enum SortOptions {
    #[default]
    VolumeAsc,
    VolumeDesc,
    ChangeAsc,
    ChangeDesc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriceChange {
    Increased,
    Decreased,
}

#[derive(Clone, Copy)]
pub struct TickerRowData {
    pub ticker: Ticker,
    pub stats: TickerStats,
}

#[derive(Default)]
pub struct TickerRows {
    rows: Vec<TickerRowData>,
    index: FxHashMap<Ticker, usize>,
    display: FxHashMap<Ticker, TickerDisplayData>,
}

impl TickerRows {
    pub fn ingest(
        &mut self,
        venue: Venue,
        stats: HashMap<Ticker, TickerStats>,
        metadata: &MarketMetadata,
    ) -> Vec<Ticker> {
        let mut sign_flipped = Vec::new();
        let tickers = metadata.tickers();

        for (ticker, new_stats) in stats
            .into_iter()
            .filter(|(t, _)| tickers.contains_key(t) && t.exchange.venue() == venue)
        {
            let precision = tickers
                .get(&ticker)
                .and_then(|info| info.as_ref().map(|ti| ti.min_ticksize));

            if let Some(&idx) = self.index.get(&ticker) {
                let row = &mut self.rows[idx];
                let previous_price = Some(row.stats.mark_price);
                row.stats = new_stats;

                let new_display =
                    compute_display_data(&ticker, &row.stats, previous_price, precision);
                let new_positive = new_display.card_color_alpha >= 0.0;
                if let Some(old_display) = self.display.insert(ticker, new_display)
                    && (old_display.card_color_alpha >= 0.0) != new_positive
                {
                    sign_flipped.push(ticker);
                }
            } else {
                let idx = self.rows.len();
                self.rows.push(TickerRowData {
                    ticker,
                    stats: new_stats,
                });
                self.index.insert(ticker, idx);

                self.display.insert(
                    ticker,
                    compute_display_data(&ticker, &self.rows[idx].stats, None, precision),
                );
            }
        }

        sign_flipped
    }

    pub fn sort(&mut self, option: SortOptions) {
        self.rows
            .sort_unstable_by(|a, b| compare_ticker_rows_by_sort(a, b, option));
        self.rebuild_index();
    }

    pub fn reset_price_flash(&mut self, metadata: &MarketMetadata) {
        self.display.clear();
        let tickers = metadata.tickers();

        for row in &self.rows {
            let precision = tickers
                .get(&row.ticker)
                .and_then(|info| info.as_ref().map(|ti| ti.min_ticksize));
            self.display.insert(
                row.ticker,
                compute_display_data(&row.ticker, &row.stats, None, precision),
            );
        }
    }

    pub fn display(&self, ticker: &Ticker) -> Option<&TickerDisplayData> {
        self.display.get(ticker)
    }

    pub fn contains(&self, ticker: &Ticker) -> bool {
        self.index.contains_key(ticker)
    }

    pub fn as_slice(&self) -> &[TickerRowData] {
        &self.rows
    }

    fn rebuild_index(&mut self) {
        self.index.clear();
        for (i, row) in self.rows.iter().enumerate() {
            self.index.insert(row.ticker, i);
        }
    }
}

pub struct Preferences {
    favorites: FxHashSet<Ticker>,
    exchanges: FxHashSet<Venue>,
    markets: FxHashSet<MarketKind>,
    sort: SortOptions,
    show_favorites: bool,
    show_sparklines: bool,
}

impl From<&Settings> for Preferences {
    fn from(settings: &Settings) -> Self {
        Self {
            favorites: settings.favorited_tickers.iter().copied().collect(),
            exchanges: settings.selected_exchanges.iter().copied().collect(),
            markets: settings.selected_markets.iter().copied().collect(),
            sort: settings.selected_sort_option,
            show_favorites: settings.show_favorites,
            show_sparklines: settings.show_sparklines,
        }
    }
}

impl Preferences {
    pub fn to_settings(&self) -> Settings {
        Settings {
            favorited_tickers: self.favorites.iter().copied().collect(),
            show_favorites: self.show_favorites,
            selected_sort_option: self.sort,
            selected_exchanges: self.exchanges.iter().copied().collect(),
            selected_markets: self.markets.iter().copied().collect(),
            show_sparklines: self.show_sparklines,
        }
    }

    pub fn toggle_favorite(&mut self, ticker: Ticker) {
        if !self.favorites.remove(&ticker) {
            self.favorites.insert(ticker);
        }
    }

    pub fn is_favorite(&self, ticker: &Ticker) -> bool {
        self.favorites.contains(ticker)
    }

    pub fn has_favorites(&self) -> bool {
        !self.favorites.is_empty()
    }

    pub fn toggle_show_favorites(&mut self) {
        self.show_favorites = !self.show_favorites;
    }

    pub fn show_favorites(&self) -> bool {
        self.show_favorites
    }

    pub fn show_sparklines(&self) -> bool {
        self.show_sparklines
    }

    pub fn set_show_sparklines(&mut self, enabled: bool) {
        self.show_sparklines = enabled;
    }

    pub fn cycle_sort(&mut self, option: SortOptions) {
        if self.sort == option {
            self.sort = match self.sort {
                SortOptions::VolumeDesc => SortOptions::VolumeAsc,
                SortOptions::VolumeAsc => SortOptions::VolumeDesc,
                SortOptions::ChangeDesc => SortOptions::ChangeAsc,
                SortOptions::ChangeAsc => SortOptions::ChangeDesc,
            };
        } else {
            self.sort = option;
        }
    }

    pub fn sort(&self) -> SortOptions {
        self.sort
    }

    pub fn toggle_market(&mut self, market: MarketKind) -> bool {
        if self.markets.remove(&market) {
            false
        } else {
            self.markets.insert(market);
            true
        }
    }

    pub fn is_market_selected(&self, market: &MarketKind) -> bool {
        self.markets.contains(market)
    }

    pub fn select_exchange(&mut self, venue: Venue) {
        self.exchanges.insert(venue);
    }

    pub fn deselect_exchange(&mut self, venue: Venue) {
        self.exchanges.remove(&venue);
    }

    pub fn is_exchange_selected(&self, venue: &Venue) -> bool {
        self.exchanges.contains(venue)
    }

    pub fn selected_exchanges(&self) -> &FxHashSet<Venue> {
        &self.exchanges
    }

    pub fn filter_indices_into(
        &self,
        rows: &TickerRows,
        search_upper: &str,
        excluded: Option<&FxHashSet<Ticker>>,
        out: &mut FilteredIndices,
    ) {
        out.favorites.clear();
        out.rest.clear();

        let slice = rows.as_slice();
        let matches = |row: &TickerRowData| {
            !excluded.is_some_and(|ex| ex.contains(&row.ticker))
                && self.markets.contains(&row.ticker.market_type())
                && self.exchanges.contains(&row.ticker.exchange.venue())
        };

        if search_upper.is_empty() {
            if self.show_favorites {
                out.favorites.reserve(self.favorites.len());
            }
            out.rest.reserve(slice.len());

            for (idx, row) in slice.iter().enumerate() {
                if !matches(row) {
                    continue;
                }
                if self.show_favorites && self.favorites.contains(&row.ticker) {
                    out.favorites.push(idx);
                } else {
                    out.rest.push(idx);
                }
            }
            return;
        }

        let mut fav_ranked: Vec<(usize, SearchRank)> = Vec::new();
        let mut rest_ranked: Vec<(usize, SearchRank)> = Vec::new();

        for (idx, row) in slice.iter().enumerate() {
            if !matches(row) {
                continue;
            }
            let Some(rank) = calc_search_rank(&row.ticker, search_upper) else {
                continue;
            };
            if self.show_favorites && self.favorites.contains(&row.ticker) {
                fav_ranked.push((idx, rank));
            } else {
                rest_ranked.push((idx, rank));
            }
        }

        let cmp_ranked = |&(ia, ra): &(usize, SearchRank), &(ib, rb): &(usize, SearchRank)| {
            (ra.bucket, ra.pos)
                .cmp(&(rb.bucket, rb.pos))
                .then_with(|| compare_ticker_rows_by_sort(&slice[ia], &slice[ib], self.sort))
                .then_with(|| ra.len.cmp(&rb.len))
        };

        fav_ranked.sort_by(cmp_ranked);
        rest_ranked.sort_by(cmp_ranked);

        out.favorites.reserve(fav_ranked.len());
        out.favorites.extend(fav_ranked.into_iter().map(|(i, _)| i));
        out.rest.reserve(rest_ranked.len());
        out.rest.extend(rest_ranked.into_iter().map(|(i, _)| i));
    }
}

#[derive(Default)]
pub struct FilteredIndices {
    favorites: Vec<usize>,
    rest: Vec<usize>,
}

impl FilteredIndices {
    pub fn as_rows<'a>(&'a self, rows: &'a [TickerRowData]) -> FilteredRows<'a> {
        FilteredRows {
            rows,
            favorites: &self.favorites,
            rest: &self.rest,
        }
    }
}

pub struct FilteredRows<'a> {
    rows: &'a [TickerRowData],
    favorites: &'a [usize],
    rest: &'a [usize],
}

impl<'a> FilteredRows<'a> {
    pub fn len(&self) -> usize {
        self.favorites.len() + self.rest.len()
    }

    pub fn is_empty(&self) -> bool {
        self.favorites.is_empty() && self.rest.is_empty()
    }

    pub fn favorites_len(&self) -> usize {
        self.favorites.len()
    }

    pub fn get(&self, idx: usize) -> &'a TickerRowData {
        if idx < self.favorites.len() {
            &self.rows[self.favorites[idx]]
        } else {
            &self.rows[self.rest[idx - self.favorites.len()]]
        }
    }

    pub fn position(&self, ticker: &Ticker) -> Option<usize> {
        self.favorites
            .iter()
            .position(|&i| self.rows[i].ticker == *ticker)
            .or_else(|| {
                self.rest
                    .iter()
                    .position(|&i| self.rows[i].ticker == *ticker)
                    .map(|i| self.favorites.len() + i)
            })
    }
}

pub struct TickerCatalog {
    rows: TickerRows,
    preferences: Preferences,
    search_query: String,
    filtered: FilteredIndices,
}

impl TickerCatalog {
    pub fn new(settings: &Settings) -> Self {
        Self {
            rows: TickerRows::default(),
            preferences: Preferences::from(settings),
            search_query: String::new(),
            filtered: FilteredIndices::default(),
        }
    }

    fn rebuild_filtered(&mut self) {
        self.preferences.filter_indices_into(
            &self.rows,
            &self.search_query,
            None,
            &mut self.filtered,
        );
    }

    pub fn filtered(&self) -> FilteredRows<'_> {
        self.filtered.as_rows(self.rows.as_slice())
    }

    pub fn filter_with(
        &self,
        search_upper: &str,
        excluded: Option<&FxHashSet<Ticker>>,
    ) -> FilteredIndices {
        let mut out = FilteredIndices::default();
        self.preferences
            .filter_indices_into(&self.rows, search_upper, excluded, &mut out);
        out
    }

    pub fn rows_slice(&self) -> &[TickerRowData] {
        self.rows.as_slice()
    }

    pub fn display(&self, ticker: &Ticker) -> Option<&TickerDisplayData> {
        self.rows.display(ticker)
    }

    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    pub fn preferences(&self) -> &Preferences {
        &self.preferences
    }

    pub fn set_search_query(&mut self, query: &str) {
        self.search_query = query.to_uppercase();
        self.rebuild_filtered();
    }

    pub fn cycle_sort(&mut self, option: SortOptions) {
        self.preferences.cycle_sort(option);
        self.rows.sort(self.preferences.sort());
        self.rebuild_filtered();
    }

    pub fn toggle_favorite(&mut self, ticker: Ticker) {
        if self.rows.contains(&ticker) {
            self.preferences.toggle_favorite(ticker);
            if self.preferences.show_favorites() {
                self.rebuild_filtered();
            }
        }
    }

    pub fn toggle_show_favorites(&mut self) {
        self.preferences.toggle_show_favorites();
        self.rebuild_filtered();
    }

    pub fn toggle_market(&mut self, market: MarketKind) -> bool {
        let selected = self.preferences.toggle_market(market);
        self.rebuild_filtered();
        selected
    }

    pub fn select_exchange(&mut self, venue: Venue) {
        self.preferences.select_exchange(venue);
        self.rebuild_filtered();
    }

    pub fn deselect_exchange(&mut self, venue: Venue) {
        self.preferences.deselect_exchange(venue);
        self.rebuild_filtered();
    }

    pub fn ingest_stats(
        &mut self,
        venue: Venue,
        stats: HashMap<Ticker, TickerStats>,
        metadata: &MarketMetadata,
        sort: bool,
    ) -> Vec<Ticker> {
        let sign_flipped = self.rows.ingest(venue, stats, metadata);
        if sort {
            self.rows.sort(self.preferences.sort());
        }
        self.rebuild_filtered();
        sign_flipped
    }

    pub fn sort_rows(&mut self) {
        self.rows.sort(self.preferences.sort());
        self.rebuild_filtered();
    }

    pub fn reset_price_flash(&mut self, metadata: &MarketMetadata) {
        self.rows.reset_price_flash(metadata);
    }

    pub fn set_show_sparklines(&mut self, enabled: bool) {
        self.preferences.set_show_sparklines(enabled);
    }
}

#[derive(Clone)]
pub struct TickerDisplayData {
    pub display_ticker: String,
    pub daily_change_pct: String,
    pub volume_display: String,
    pub mark_price_display: Option<String>,
    pub price_unchanged_part: Option<String>,
    pub price_changed_part: Option<String>,
    pub price_change: Option<PriceChange>,
    pub card_color_alpha: f32,
}

pub fn compare_ticker_rows_by_sort(
    a: &TickerRowData,
    b: &TickerRowData,
    selected_sort_option: SortOptions,
) -> Ordering {
    match selected_sort_option {
        SortOptions::VolumeDesc => b.stats.daily_volume.cmp(&a.stats.daily_volume),
        SortOptions::VolumeAsc => a.stats.daily_volume.cmp(&b.stats.daily_volume),
        SortOptions::ChangeDesc => b.stats.daily_price_chg.total_cmp(&a.stats.daily_price_chg),
        SortOptions::ChangeAsc => a.stats.daily_price_chg.total_cmp(&b.stats.daily_price_chg),
    }
}

/// Rank for search matching (lower = better).
///
/// Bucket match kind first, then apply selected sort as the primary tiebreaker:
/// exact > prefix > suffix > substring > (no match)
///
/// Length is only used as a last-resort tiebreak (after sort), to avoid
/// "shortest label wins" outcomes for queries like "USDTP".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchRank {
    pub bucket: u8,
    pub pos: u16,
    pub len: u16,
}

/// Calculates a search rank for matching (lower = better match).
pub fn calc_search_rank(ticker: &Ticker, query: &str) -> Option<SearchRank> {
    if query.is_empty() {
        return Some(SearchRank {
            bucket: 0,
            pos: 0,
            len: 0,
        });
    }

    let (mut display_str, _) = ticker.display_symbol_and_type();
    let (mut raw_str, _) = ticker.to_full_symbol_and_type();

    display_str = display_str.to_uppercase();
    raw_str = raw_str.to_uppercase();

    let suffix = market_suffix(ticker.market_type());
    let is_perp = !suffix.is_empty();

    let display_suffixed = format!("{display_str}{suffix}");
    let raw_suffixed = format!("{raw_str}{suffix}");

    // For perps: do NOT allow "exact match" on the unsuffixed candidates, since the UI
    // label is effectively suffixed (e.g., "...P") and unsuffixed exact hits are misleading.
    let score_candidate = |cand: &str, allow_exact: bool| -> Option<SearchRank> {
        let (bucket, pos) = if allow_exact && cand == query {
            (0_u8, 0_usize) // exact
        } else if cand.starts_with(query) {
            (1_u8, 0_usize) // prefix
        } else if cand.ends_with(query) {
            (2_u8, 0_usize) // suffix
        } else if let Some(p) = cand.find(query) {
            (3_u8, p) // substring
        } else {
            return None;
        };

        Some(SearchRank {
            bucket,
            pos: (pos.min(u16::MAX as usize)) as u16,
            len: (cand.len().min(u16::MAX as usize)) as u16,
        })
    };

    let mut best: Option<SearchRank> = None;

    // consider both "display" and "raw" representations, but with
    // explicit match-kind bucketing + a perp exact-match rule.
    for (cand, allow_exact) in [
        (display_str.as_str(), !is_perp),
        (display_suffixed.as_str(), true),
        (raw_str.as_str(), !is_perp),
        (raw_suffixed.as_str(), true),
    ] {
        let Some(rank) = score_candidate(cand, allow_exact) else {
            continue;
        };

        best = Some(match best {
            None => rank,
            Some(cur) => {
                // Lower bucket wins; then earlier position; then shorter candidate.
                if (rank.bucket, rank.pos, rank.len) < (cur.bucket, cur.pos, cur.len) {
                    rank
                } else {
                    cur
                }
            }
        });
    }

    best
}

pub fn market_suffix(market: MarketKind) -> &'static str {
    match market {
        MarketKind::Spot => "",
        MarketKind::LinearPerps | MarketKind::InversePerps => "P",
    }
}

pub fn compute_display_data(
    ticker: &Ticker,
    stats: &TickerStats,
    previous_price: Option<Price>,
    precision: Option<MinTicksize>,
) -> TickerDisplayData {
    let (display_ticker, _market) = ticker.display_symbol_and_type();

    let current_price = stats.mark_price;
    let current_price_display = price_to_display_string(current_price, precision);
    let price_parts = previous_price
        .and_then(|prev_price| split_price_changes(prev_price, current_price, precision))
        .or_else(|| {
            current_price_display
                .clone()
                .map(|price| (price, String::new(), None))
        });

    let (price_unchanged_part, price_changed_part, price_change) = price_parts
        .map(|(unchanged, changed, change)| (Some(unchanged), Some(changed), change))
        .unwrap_or((None, None, None));

    TickerDisplayData {
        display_ticker,
        daily_change_pct: super::util::pct_change(stats.daily_price_chg),
        volume_display: super::util::currency_abbr(stats.daily_volume.to_f32_lossy()),
        mark_price_display: current_price_display,
        price_unchanged_part,
        price_changed_part,
        price_change,
        card_color_alpha: { (stats.daily_price_chg / 8.0).clamp(-1.0, 1.0) },
    }
}

fn split_price_changes(
    previous_price: Price,
    current_price: Price,
    precision: Option<MinTicksize>,
) -> Option<(String, String, Option<PriceChange>)> {
    let curr_str = price_to_display_string(current_price, precision)?;

    if previous_price == current_price {
        return Some((curr_str, String::new(), None));
    }

    let prev_str = price_to_display_string(previous_price, precision)?;

    if prev_str == curr_str {
        return Some((curr_str, String::new(), None));
    }

    let direction = Some(if current_price > previous_price {
        PriceChange::Increased
    } else {
        PriceChange::Decreased
    });

    let split_index = prev_str
        .bytes()
        .zip(curr_str.bytes())
        .position(|(prev, curr)| prev != curr)
        .unwrap_or_else(|| prev_str.len().min(curr_str.len()));

    let unchanged_part = curr_str[..split_index].to_string();
    let changed_part = curr_str[split_index..].to_string();

    Some((unchanged_part, changed_part, direction))
}

fn price_to_display_string(price: Price, precision: Option<MinTicksize>) -> Option<String> {
    precision.map(|precision| price.to_string(precision))
}
