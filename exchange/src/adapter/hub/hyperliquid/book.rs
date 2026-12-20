use crate::{
    depth::{DeOrder, DepthPayload},
    serde_util::de_string_to_number,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use flate2::read::DeflateDecoder;
use serde::Deserialize;
use std::io::Read;

const MAX_DECOMPRESSED_DIFF_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub(super) enum BookError {
    #[error("invalid base64 compressed diff: {0}")]
    Base64(#[from] base64::DecodeError),
    #[error("failed to decompress l2 diff: {0}")]
    Decompress(#[from] std::io::Error),
    #[error("decompressed l2 diff exceeded {MAX_DECOMPRESSED_DIFF_BYTES} bytes")]
    DecompressedTooLarge,
    #[error("invalid l2 diff JSON: {0}")]
    DiffJson(#[from] serde_json::Error),
    #[error("symbol mismatch: expected {expected}, got {got}")]
    SymbolMismatch { expected: String, got: String },
    #[error("received l2 diff before initial snapshot")]
    DiffBeforeSnapshot,
    #[error("invalid {side} removal index {index} for length {len}")]
    InvalidRemovalIndex {
        side: &'static str,
        index: usize,
        len: usize,
    },
    #[error("duplicate {side} removal index {index}")]
    DuplicateRemovalIndex { side: &'static str, index: usize },
    #[error("invalid {side} level: price={price}, size={size}")]
    InvalidLevel {
        side: &'static str,
        price: f64,
        size: f64,
    },
}

#[derive(Debug, Deserialize)]
pub(super) struct L2Snapshot {
    coin: String,
    time: u64,
    levels: [Vec<SnapshotLevel>; 2],
}

#[derive(Debug, Deserialize)]
struct SnapshotLevel {
    #[serde(deserialize_with = "de_string_to_number")]
    px: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    sz: f64,
}

#[derive(Debug, Deserialize)]
pub(super) struct L2Diff {
    #[serde(rename = "c")]
    coin: String,
    #[serde(rename = "t")]
    time: u64,
    #[serde(rename = "l")]
    levels: [Vec<DiffLevel>; 2],
    #[serde(rename = "r")]
    removals: [Vec<usize>; 2],
}

#[derive(Debug, Deserialize)]
struct DiffLevel {
    #[serde(rename = "p", deserialize_with = "de_string_to_number")]
    price: f64,
    #[serde(rename = "s", deserialize_with = "de_string_to_number")]
    size: f64,
}

#[derive(Debug, Deserialize)]
pub(super) enum L2WirePayload {
    #[serde(rename = "s")]
    Snapshot(L2Snapshot),
    #[serde(rename = "u")]
    Diff(L2Diff),
    #[serde(rename = "c")]
    CompressedDiff(String),
}

impl L2WirePayload {
    pub(super) fn into_update(self) -> Result<L2Update, BookError> {
        match self {
            Self::Snapshot(snapshot) => Ok(L2Update::Snapshot(snapshot)),
            Self::Diff(diff) => Ok(L2Update::Diff(diff)),
            Self::CompressedDiff(encoded) => {
                let compressed = BASE64.decode(encoded.as_bytes())?;
                let mut decompressed = Vec::new();
                DeflateDecoder::new(compressed.as_slice())
                    .take(MAX_DECOMPRESSED_DIFF_BYTES as u64 + 1)
                    .read_to_end(&mut decompressed)?;

                if decompressed.len() > MAX_DECOMPRESSED_DIFF_BYTES {
                    return Err(BookError::DecompressedTooLarge);
                }

                let diff = serde_json::from_slice(&decompressed)?;
                Ok(L2Update::Diff(diff))
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum L2Update {
    Snapshot(L2Snapshot),
    Diff(L2Diff),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RawLevel {
    price: f64,
    size: f64,
}

impl RawLevel {
    fn new(price: f64, size: f64, side: &'static str) -> Result<Self, BookError> {
        if !price.is_finite() || price <= 0.0 || !size.is_finite() || size <= 0.0 {
            return Err(BookError::InvalidLevel { side, price, size });
        }

        Ok(Self { price, size })
    }

    fn into_de_order(self) -> DeOrder {
        DeOrder {
            price: self.price,
            qty: self.size,
        }
    }
}

struct BookSides {
    bids: Vec<RawLevel>,
    asks: Vec<RawLevel>,
}

impl BookSides {
    fn to_payload(&self, time: u64) -> DepthPayload {
        DepthPayload {
            last_update_id: time,
            time: time.into(),
            bids: self
                .bids
                .iter()
                .copied()
                .map(RawLevel::into_de_order)
                .collect(),
            asks: self
                .asks
                .iter()
                .copied()
                .map(RawLevel::into_de_order)
                .collect(),
        }
    }
}

pub(super) struct HyperliquidBook {
    coin: String,
    sides: Option<BookSides>,
}

impl HyperliquidBook {
    pub(super) fn new(coin: String) -> Self {
        Self { coin, sides: None }
    }

    pub(super) fn coin(&self) -> &str {
        &self.coin
    }

    pub(super) fn clear(&mut self) {
        self.sides = None;
    }

    pub(super) fn apply(&mut self, update: L2Update) -> Result<DepthPayload, BookError> {
        match update {
            L2Update::Snapshot(snapshot) => self.apply_snapshot(snapshot),
            L2Update::Diff(diff) => self.apply_diff(diff),
        }
    }

    fn apply_snapshot(&mut self, snapshot: L2Snapshot) -> Result<DepthPayload, BookError> {
        self.check_coin(&snapshot.coin)?;

        let mut bids = snapshot.levels[0]
            .iter()
            .map(|level| RawLevel::new(level.px, level.sz, "bids"))
            .collect::<Result<Vec<_>, _>>()?;
        let mut asks = snapshot.levels[1]
            .iter()
            .map(|level| RawLevel::new(level.px, level.sz, "asks"))
            .collect::<Result<Vec<_>, _>>()?;

        sort_levels(&mut bids, true);
        sort_levels(&mut asks, false);

        let sides = BookSides { bids, asks };
        let payload = sides.to_payload(snapshot.time);
        self.sides = Some(sides);
        Ok(payload)
    }

    fn apply_diff(&mut self, diff: L2Diff) -> Result<DepthPayload, BookError> {
        self.check_coin(&diff.coin)?;

        let current = self.sides.as_ref().ok_or(BookError::DiffBeforeSnapshot)?;
        let bids = apply_side_diff(
            &current.bids,
            &diff.removals[0],
            &diff.levels[0],
            "bids",
            true,
        )?;
        let asks = apply_side_diff(
            &current.asks,
            &diff.removals[1],
            &diff.levels[1],
            "asks",
            false,
        )?;

        let sides = BookSides { bids, asks };
        let payload = sides.to_payload(diff.time);
        self.sides = Some(sides);
        Ok(payload)
    }

    fn check_coin(&self, got: &str) -> Result<(), BookError> {
        if got != self.coin {
            return Err(BookError::SymbolMismatch {
                expected: self.coin.clone(),
                got: got.to_string(),
            });
        }
        Ok(())
    }
}

fn apply_side_diff(
    current: &[RawLevel],
    removals: &[usize],
    updates: &[DiffLevel],
    side: &'static str,
    descending: bool,
) -> Result<Vec<RawLevel>, BookError> {
    let mut removed = vec![false; current.len()];
    for &index in removals {
        let slot = removed
            .get_mut(index)
            .ok_or(BookError::InvalidRemovalIndex {
                side,
                index,
                len: current.len(),
            })?;
        if *slot {
            return Err(BookError::DuplicateRemovalIndex { side, index });
        }
        *slot = true;
    }

    let mut next: Vec<RawLevel> = current
        .iter()
        .zip(removed)
        .filter_map(|(&level, is_removed)| (!is_removed).then_some(level))
        .collect();

    for update in updates {
        let incoming = RawLevel::new(update.price, update.size, side)?;
        if let Some(existing) = next.iter_mut().find(|level| level.price == incoming.price) {
            existing.size = incoming.size;
        } else {
            next.push(incoming);
        }
    }

    sort_levels(&mut next, descending);
    Ok(next)
}

fn sort_levels(levels: &mut [RawLevel], descending: bool) {
    if descending {
        levels.sort_by(|a, b| b.price.total_cmp(&a.price));
    } else {
        levels.sort_by(|a, b| a.price.total_cmp(&b.price));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::DeflateEncoder};
    use serde_json::json;
    use std::io::Write;

    fn compress_json(value: &serde_json::Value) -> String {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(value.to_string().as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();
        BASE64.encode(compressed)
    }

    fn levels(orders: &[DeOrder]) -> Vec<(f64, f64)> {
        orders.iter().map(|o| (o.price, o.qty)).collect()
    }

    fn sample_snapshot(coin: &str, time: u64) -> L2Update {
        let payload = json!({
            "s": {
                "coin": coin,
                "time": time,
                "levels": [
                    [
                        {"px": "101", "sz": "5", "n": 1},
                        {"px": "105", "sz": "1", "n": 2},
                        {"px": "103", "sz": "3", "n": 1},
                        {"px": "102", "sz": "4", "n": 1},
                        {"px": "104", "sz": "2", "n": 1}
                    ],
                    [
                        {"px": "110", "sz": "5", "n": 1},
                        {"px": "107", "sz": "2", "n": 1},
                        {"px": "109", "sz": "4", "n": 1},
                        {"px": "108", "sz": "3", "n": 1}
                    ]
                ]
            }
        });
        serde_json::from_value::<L2WirePayload>(payload)
            .unwrap()
            .into_update()
            .unwrap()
    }

    #[test]
    fn compressed_and_uncompressed_diffs_decode_equivalently() {
        let diff_json = json!({
            "c": "BTC",
            "t": 150,
            "l": [
                [{"p": "106", "s": "6"}, {"p": "104", "s": "2.5"}],
                [{"p": "108", "s": "3.5"}, {"p": "111", "s": "7"}]
            ],
            "r": [[3, 1], [0, 3]]
        });

        let uncompressed = serde_json::from_value::<L2WirePayload>(json!({ "u": diff_json }))
            .unwrap()
            .into_update()
            .unwrap();
        let compressed =
            serde_json::from_value::<L2WirePayload>(json!({ "c": compress_json(&diff_json) }))
                .unwrap()
                .into_update()
                .unwrap();

        let mut book_u = HyperliquidBook::new("BTC".to_string());
        let mut book_c = HyperliquidBook::new("BTC".to_string());
        book_u.apply(sample_snapshot("BTC", 100)).unwrap();
        book_c.apply(sample_snapshot("BTC", 100)).unwrap();

        let out_u = book_u.apply(uncompressed).unwrap();
        let out_c = book_c.apply(compressed).unwrap();

        assert_eq!(out_u.last_update_id, 150);
        assert_eq!(out_c.last_update_id, 150);
        assert_eq!(levels(&out_u.bids), levels(&out_c.bids));
        assert_eq!(levels(&out_u.asks), levels(&out_c.asks));
        assert_eq!(
            levels(&out_u.bids),
            vec![
                (106.0, 6.0),
                (105.0, 1.0),
                (104.0, 2.5),
                (103.0, 3.0),
                (101.0, 5.0)
            ]
        );
        assert_eq!(
            levels(&out_u.asks),
            vec![(108.0, 3.5), (109.0, 4.0), (111.0, 7.0)]
        );
    }
}
