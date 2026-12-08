use data::tickers_table::FilteredRows;
use exchange::{Ticker, adapter::Venue};
use iced::widget::scrollable::{self, AbsoluteOffset};

pub(super) const OVERSCAN_BUFFER: usize = 3;
pub(super) const CARD_SPACING: f32 = 4.0;
pub(super) const COMPACT_ROW_HEIGHT: f32 = 28.0;
pub(super) const COMPACT_ROW_SPACING: f32 = 2.0;
const COMPACT_ROW_PITCH: f32 = COMPACT_ROW_HEIGHT + COMPACT_ROW_SPACING;
pub(super) const TICKER_CARD_BODY_HEIGHT: f32 = 56.0;
const TICKER_CARD_HEIGHT: f32 = TICKER_CARD_BODY_HEIGHT + CARD_SPACING;

const EXPANDED_CARD_BODY_HEIGHT: f32 = 238.0;
const EXPANDED_CARD_SPARKLINE_EXTRA: f32 = 88.0;

pub(super) const RULE_HEIGHT: f32 = 1.0;
pub(super) const FAVORITES_SEPARATOR_PAD: f32 = 4.0;
const FAVORITES_SEPARATOR_HEIGHT: f32 = 2.0 * FAVORITES_SEPARATOR_PAD + RULE_HEIGHT;
const FAVORITES_EMPTY_SEPARATOR_HEIGHT: f32 =
    SORT_FILTER_SUMMARY_HEIGHT + SORT_FILTER_SPACING + RULE_HEIGHT + FAVORITES_SEPARATOR_PAD;

pub(super) const CONTENT_SPACING: f32 = 8.0;
pub(super) const TOP_BAR_HEIGHT: f32 = 28.0;
pub(super) const SORT_FILTER_SPACING: f32 = 8.0;
pub(super) const SORT_FILTER_BTN_HEIGHT: f32 = 28.0;
pub(super) const EXCHANGE_FILTER_SPACING: f32 = 4.0;
pub(super) const EXCHANGE_FILTER_PADDING: f32 = 2.0;
pub(super) const SORT_FILTER_SUMMARY_HEIGHT: f32 = 18.0;

const fn sort_and_filter_height() -> f32 {
    let venue_count = Venue::ALL.len() as f32;
    let exchange_row_h = SORT_FILTER_BTN_HEIGHT + 2.0 * EXCHANGE_FILTER_PADDING;
    let exchange_filters_h =
        venue_count * exchange_row_h + (venue_count - 1.0) * EXCHANGE_FILTER_SPACING;
    // 5 horizontal rules (1px), sort row, market row, exchange filters, summary
    let rules_h = 5.0 * RULE_HEIGHT;
    let rows_h = SORT_FILTER_BTN_HEIGHT * 2.0 + exchange_filters_h + SORT_FILTER_SUMMARY_HEIGHT;
    // 9 children => 8 gaps of SORT_FILTER_SPACING
    rules_h + rows_h + 8.0 * SORT_FILTER_SPACING
}

pub(super) const SORT_AND_FILTER_HEIGHT: f32 = sort_and_filter_height();
pub(super) const DEFAULT_VIEWPORT_HEIGHT: f32 = 800.0;

#[derive(Default)]
pub(super) struct ListLayout {
    scroll_offset: AbsoluteOffset,
    viewport_height: Option<f32>,
    expanded: Option<Ticker>,
    show_sort_options: bool,
}

impl ListLayout {
    pub(super) fn scrolled(&mut self, viewport: scrollable::Viewport) {
        self.scroll_offset = viewport.absolute_offset();
        let height = viewport.bounds().height;
        if height > 0.0 {
            self.viewport_height = Some(height);
        }
    }

    pub(super) fn set_viewport_height(&mut self, height: f32) -> bool {
        if height > 0.0 && self.viewport_height.map(f32::to_bits) != Some(height.to_bits()) {
            self.viewport_height = Some(height);
            true
        } else {
            false
        }
    }

    pub(super) fn toggle_sort_options(&mut self) {
        self.show_sort_options = !self.show_sort_options;
    }

    pub(super) fn show_sort_options(&self) -> bool {
        self.show_sort_options
    }

    pub(super) fn expand(&mut self, ticker: Option<Ticker>) -> bool {
        if self.expanded == ticker {
            return false;
        }
        self.expanded = ticker;
        true
    }

    pub(super) fn expanded(&self) -> Option<Ticker> {
        self.expanded
    }

    pub(super) fn scroll_y(&self) -> f32 {
        self.scroll_offset.y
    }

    pub(super) fn viewport_height(&self) -> Option<f32> {
        self.viewport_height
    }

    pub(super) fn header_offset(&self) -> f32 {
        TOP_BAR_HEIGHT
            + CONTENT_SPACING
            + if self.show_sort_options {
                SORT_AND_FILTER_HEIGHT + CONTENT_SPACING
            } else {
                0.0
            }
    }

    pub(super) fn separator_height(show_favorites: bool, fav_n: usize) -> f32 {
        if !show_favorites {
            0.0
        } else if fav_n == 0 {
            FAVORITES_EMPTY_SEPARATOR_HEIGHT
        } else {
            FAVORITES_SEPARATOR_HEIGHT
        }
    }

    pub(super) fn expanded_card_height(has_sparkline: bool) -> f32 {
        EXPANDED_CARD_BODY_HEIGHT
            + if has_sparkline {
                EXPANDED_CARD_SPARKLINE_EXTRA
            } else {
                0.0
            }
    }

    pub(super) fn virtual_list(
        &self,
        rows: &FilteredRows<'_>,
        show_favorites: bool,
        expanded_has_sparkline: impl Fn(&Ticker) -> bool,
    ) -> VirtualListConfig {
        let fav_n = rows.favorites_len();
        let sep_block_height = Self::separator_height(show_favorites, fav_n);
        let gap = show_favorites.then_some((fav_n, sep_block_height + CARD_SPACING));

        let expanded = self.expanded.and_then(|expanded_ticker| {
            let data_idx = rows.position(&expanded_ticker)?;
            let virt_idx = match gap {
                Some((gap_idx, _)) if data_idx >= gap_idx => data_idx + 1,
                _ => data_idx,
            };
            let body_h = Self::expanded_card_height(expanded_has_sparkline(&expanded_ticker));
            Some((virt_idx, body_h + CARD_SPACING))
        });

        VirtualListConfig {
            row_height: TICKER_CARD_HEIGHT,
            header_offset: self.header_offset(),
            overscan: OVERSCAN_BUFFER,
            gap,
            expanded,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct VirtualListConfig {
    row_height: f32,
    header_offset: f32,
    overscan: usize,
    /// Optional (virtual_index, height) for a non-row separator (e.g. favorites divider).
    gap: Option<(usize, f32)>,
    /// Optional (virtual_index, height) for an expanded ticker card.
    expanded: Option<(usize, f32)>,
}

fn header_offset_compact(selected_count: usize) -> f32 {
    let selected_block_height = if selected_count > 0 {
        let rows_h = (selected_count as f32) * COMPACT_ROW_HEIGHT;
        let gaps_h = ((selected_count.saturating_sub(1)) as f32) * COMPACT_ROW_SPACING;
        rows_h + gaps_h
    } else {
        0.0
    };

    TOP_BAR_HEIGHT
        + CONTENT_SPACING
        + if selected_count > 0 {
            selected_block_height + RULE_HEIGHT + (2.0 * CONTENT_SPACING)
        } else {
            0.0
        }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VirtualItemIndex {
    Row(usize),
    Gap,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct VirtualWindow {
    pub(super) first: usize,
    pub(super) last: usize,
    pub(super) visible_first: usize,
    pub(super) visible_last: usize,
    pub(super) top_space: f32,
    pub(super) bottom_space: f32,
}

impl VirtualListConfig {
    pub(super) fn compact(selected_count: usize) -> Self {
        Self {
            row_height: COMPACT_ROW_PITCH,
            header_offset: header_offset_compact(selected_count),
            overscan: OVERSCAN_BUFFER,
            gap: None,
            expanded: None,
        }
    }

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

    pub(super) fn virtual_to_item(&self, idx: usize) -> VirtualItemIndex {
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

    pub(super) fn window(
        &self,
        scroll_y: f32,
        viewport_h: f32,
        total_rows: usize,
    ) -> VirtualWindow {
        let vcount = self.virtual_count(total_rows);
        let total_h = self.total_height(total_rows);
        let max_scroll = (self.header_offset + total_h - viewport_h).max(0.0);
        let scroll_y = scroll_y.clamp(0.0, max_scroll);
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
