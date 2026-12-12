use super::layout::{IndicatorRebuildReason, IndicatorState};
use data::chart::Basis;
use data::chart::kline::{KlineData, KlineIndexChange};
use exchange::{TickerInfo, Trade};

pub enum DataUpdate<'a> {
    /// Tick-only: appends the original live batch to matching tick charts.
    /// Time charts reconcile from the store instead of receiving payloads.
    TickTrades {
        ticker_info: &'a TickerInfo,
        trades: &'a [Trade],
    },
}

pub(super) enum DataUpdateEffect {
    Unchanged,
    LiveChanged,
}

impl DataUpdate<'_> {
    pub(super) fn apply(
        &self,
        basis: Basis,
        data: &mut KlineData,
        indicators: &mut IndicatorState,
        trade_data_enabled: bool,
        ticker_store: &data::TickerStore,
    ) -> DataUpdateEffect {
        let indicator_ids = indicators.incremental_ids();
        match self {
            DataUpdate::TickTrades {
                ticker_info,
                trades,
            } => {
                let Some(update) = data.ingest_tick_trades(
                    ticker_info,
                    trades,
                    basis,
                    &indicator_ids,
                    trade_data_enabled,
                    ticker_store,
                ) else {
                    return DataUpdateEffect::Unchanged;
                };
                if let Some(scope) = update.rebuild_scope {
                    let reason = if scope.is_full() {
                        IndicatorRebuildReason::BasisChanged
                    } else {
                        IndicatorRebuildReason::HistoricalDataChanged(scope)
                    };
                    indicators.mark_for_candle_ticker(data, **ticker_info, reason);
                }
                apply_live_state(
                    data,
                    indicators,
                    update.coverage_frames,
                    update.committed_bar,
                    basis,
                    trade_data_enabled,
                    ticker_store,
                );
                DataUpdateEffect::LiveChanged
            }
        }
    }
}

pub(super) fn remap_indicator_outputs(
    data: &mut KlineData,
    indicators: &mut IndicatorState,
    index_change: KlineIndexChange,
) {
    match index_change {
        KlineIndexChange::None => {}
        KlineIndexChange::Prefix(prefix) => {
            data.remap_indicator_outputs(KlineIndexChange::Prefix(prefix));
            indicators.remap_coverage(KlineIndexChange::Prefix(prefix));
        }
        KlineIndexChange::Explicit(previous_indices) => {
            data.remap_indicator_outputs(KlineIndexChange::Explicit(previous_indices.clone()));
            indicators.remap_coverage(KlineIndexChange::Explicit(previous_indices));
        }
    }
}

fn apply_live_state(
    data: &KlineData,
    indicators: &mut IndicatorState,
    mut coverage_frames: Vec<indicator_engine::IndicatorFrame>,
    committed_bar: bool,
    basis: Basis,
    trade_data_enabled: bool,
    ticker_store: &data::TickerStore,
) {
    if let Some(frame) = data.latest_indicator_frame(basis, trade_data_enabled, ticker_store) {
        coverage_frames.push(frame);
    }
    indicators.update_coverage_frames(&coverage_frames);

    if committed_bar {
        indicators.set_preview_dirty(false);
    } else {
        indicators.set_preview_dirty(true);
    }
}
