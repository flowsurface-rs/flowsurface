use data::chart::kline::BarChange;
use exchange::{TickerInfo, Timeframe, UnixMs};

const PROFILE_KLINE_RETAINED_SPANS: u64 = 8;
const PROFILE_KLINE_MAX_BARS: u64 = 250_000;

#[derive(Default)]
pub(super) struct ProfileKlineSource {
    timeframe: Option<Timeframe>,
    retained: Option<(UnixMs, UnixMs)>,
    applied: Option<(TickerInfo, Option<data::store::Candles>)>,
    revision: u64,
}

impl ProfileKlineSource {
    pub(super) fn applied_version(&self) -> Option<(TickerInfo, Option<(u64, u64)>)> {
        self.applied
            .as_ref()
            .map(|(ticker, bars)| (*ticker, bars.as_ref().map(|b| (b.generation, b.revision))))
    }

    pub(super) fn bars(&self) -> Option<&data::store::Candles> {
        self.applied.as_ref()?.1.as_ref()
    }
    pub(super) fn timeframe(&self) -> Option<Timeframe> {
        self.timeframe
    }

    pub(super) fn refresh(
        &mut self,
        store: &data::TickerStore,
        ticker: TickerInfo,
        timeframe: Timeframe,
        selection: data::store::CandleSelection,
    ) -> BarChange {
        let change = match &mut self.applied {
            Some((old, bars)) if *old == ticker => {
                store.refresh_candles(ticker, timeframe, selection, bars)
            }
            _ => {
                self.applied = Some((ticker, store.candles(ticker, timeframe, selection)));
                BarChange::Reset
            }
        };
        if change != BarChange::Unchanged {
            self.revision = self.revision.wrapping_add(1);
        }
        change
    }

    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn configure_retention(
        &mut self,
        windows: &[(UnixMs, UnixMs)],
        visible_span: u64,
        timeframe: Timeframe,
    ) -> bool {
        let timeframe_changed = self.timeframe != Some(timeframe);
        if timeframe_changed {
            self.timeframe = Some(timeframe);
            self.retained = None;
        }
        let required = windows.iter().fold(
            (UnixMs::new(u64::MAX), UnixMs::ZERO),
            |(start, end), (next_start, next_end)| (start.min(*next_start), end.max(*next_end)),
        );
        let span = visible_span.max(timeframe.to_milliseconds());
        let padding = span.saturating_mul(PROFILE_KLINE_RETAINED_SPANS);
        let timeframe_span = timeframe.to_milliseconds();
        let desired = (
            required.0.saturating_sub(padding).floor_to(timeframe),
            required
                .1
                .saturating_add(padding)
                .saturating_add(timeframe_span - 1)
                .floor_to(timeframe),
        );
        let max_span = timeframe
            .to_milliseconds()
            .saturating_mul(PROFILE_KLINE_MAX_BARS);
        let desired = cap_range(
            if range_span(required) > max_span {
                required
            } else {
                desired
            },
            max_span,
            timeframe,
        );
        let next = self
            .retained
            .filter(|current| {
                contains_range(*current, required)
                    && range_span(*current) <= range_span(desired).saturating_mul(2)
            })
            .unwrap_or(desired);
        let retained_changed = self.retained != Some(next);
        if !retained_changed && !timeframe_changed {
            return false;
        }
        self.applied = None;
        self.retained = Some(next);
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub fn retained(&self, timeframe: Timeframe) -> Option<(UnixMs, UnixMs)> {
        (self.timeframe == Some(timeframe))
            .then_some(self.retained)
            .flatten()
    }

    pub(super) fn clear(&mut self) {
        if self.timeframe.take().is_some() {
            self.retained = None;
            self.applied = None;
            self.revision = self.revision.wrapping_add(1);
        }
    }
}

fn contains_range(
    (start, end): (UnixMs, UnixMs),
    (required_start, required_end): (UnixMs, UnixMs),
) -> bool {
    required_start >= start && required_end <= end
}

fn range_span((start, end): (UnixMs, UnixMs)) -> u64 {
    end.saturating_diff(start)
}

fn cap_range(range: (UnixMs, UnixMs), max_span: u64, timeframe: Timeframe) -> (UnixMs, UnixMs) {
    if range_span(range) <= max_span {
        return range;
    }

    let start = range.0.as_u64();
    let center = start.saturating_add(range_span(range) / 2);
    let capped_start = center
        .saturating_sub(max_span / 2)
        .saturating_add(timeframe.to_milliseconds() - 1)
        / timeframe.to_milliseconds()
        * timeframe.to_milliseconds();
    let capped_start = UnixMs::new(capped_start);
    (capped_start, capped_start.saturating_add(max_span))
}
