use super::{DATA_ORIGIN, read_bounded};
use exchange::adapter::{MarketKind, Venue};
use flate2::read::DeflateDecoder;
use rustc_hash::FxHashMap;
use std::io::Read;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_MARKET_BYTES: usize = 2 << 20;
const MAX_DECODED_BYTES: usize = 8 << 20;

const FSPK_MAGIC: &[u8; 4] = b"FSPK";
const FSPK_VERSION: u8 = 1;
const FSPK_HEADER_LEN: usize = 8;
const FSPK_INNER_HEADER_LEN: usize = 16;
const FSPK_MIN_SYMBOL_BYTES: usize = 10;

pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Debug, Clone)]
pub struct SparklineSeries {
    points: Vec<u8>,
    min: f32,
    max: f32,
    rel_range: f32,
}

#[derive(Debug, Clone)]
pub struct MarketSparklines {
    updated_at: u64,
    interval_secs: u64,
    window_points: usize,
    series: FxHashMap<String, SparklineSeries>,
}

pub struct SparklineSlice<'a> {
    pub points: &'a [u8],
    pub min: f32,
    pub max: f32,
    pub rel_range: f32,
    pub window_secs: u64,
    pub start_slot: usize,
    pub window_points: usize,
}

impl MarketSparklines {
    pub fn time_bucket(&self, now_secs: u64) -> u64 {
        now_secs / self.interval_secs
    }

    pub fn is_fresh(&self, now_secs: u64) -> bool {
        (self.updated_at / self.interval_secs) >= (now_secs / self.interval_secs)
    }

    pub fn visible_slice(&self, symbol: &str, now_secs: u64) -> Option<SparklineSlice<'_>> {
        let entry = self.series.get(symbol)?;
        let points = entry.points.as_slice();
        if points.len() < 2 || self.window_points < 2 {
            return None;
        }

        let lag = (now_secs / self.interval_secs)
            .saturating_sub(self.updated_at / self.interval_secs) as usize;
        let end_slot = (self.window_points as isize - 1) - lag as isize;
        if end_slot < 1 {
            return None;
        }

        let start_slot_signed = end_slot - (points.len() as isize - 1);
        let (visible, start_slot) = if start_slot_signed < 0 {
            let skip = (-start_slot_signed) as usize;
            (points.get(skip..)?, 0)
        } else {
            (points, start_slot_signed as usize)
        };

        if visible.len() < 2 {
            return None;
        }

        Some(SparklineSlice {
            points: visible,
            min: entry.min,
            max: entry.max,
            rel_range: entry.rel_range,
            window_secs: self
                .interval_secs
                .saturating_mul(self.window_points.saturating_sub(1) as u64),
            start_slot,
            window_points: self.window_points,
        })
    }
}

fn decode_snapshot(bytes: &[u8]) -> Result<MarketSparklines, String> {
    let header = bytes
        .get(..FSPK_HEADER_LEN)
        .ok_or_else(|| "truncated FSPK header".to_string())?;
    if &header[0..4] != FSPK_MAGIC || header[4] != FSPK_VERSION {
        return Err("invalid FSPK header".to_string());
    }

    let mut inner = Vec::new();
    DeflateDecoder::new(&bytes[FSPK_HEADER_LEN..])
        .take(MAX_DECODED_BYTES as u64 + 1)
        .read_to_end(&mut inner)
        .map_err(|e| format!("deflate decode failed: {e}"))?;
    if inner.len() > MAX_DECODED_BYTES {
        return Err("decoded FSPK snapshot exceeds the allowed size".to_string());
    }

    if inner.len() < FSPK_INNER_HEADER_LEN {
        return Err("truncated FSPK inner header".to_string());
    }

    let updated_at = u64::from_le_bytes(inner[0..8].try_into().unwrap());
    let interval_min = u16::from_le_bytes(inner[8..10].try_into().unwrap());
    let max_points = inner[10];
    let count = u32::from_le_bytes(inner[12..16].try_into().unwrap()) as usize;

    if count > (inner.len() - FSPK_INNER_HEADER_LEN) / FSPK_MIN_SYMBOL_BYTES {
        return Err("FSPK symbol count exceeds payload size".to_string());
    }

    let mut pos = FSPK_INNER_HEADER_LEN;

    let mut symbols = Vec::with_capacity(count);
    for _ in 0..count {
        let len = *inner
            .get(pos)
            .ok_or_else(|| "truncated FSPK symbol length".to_string())? as usize;
        pos += 1;
        let sym_bytes = inner
            .get(pos..pos + len)
            .ok_or_else(|| "truncated FSPK symbol".to_string())?;
        let sym =
            std::str::from_utf8(sym_bytes).map_err(|e| format!("invalid FSPK symbol utf8: {e}"))?;
        symbols.push(sym.to_string());
        pos += len;
    }

    let bounds_end = pos
        .checked_add(count.saturating_mul(8))
        .ok_or_else(|| "FSPK bounds overflow".to_string())?;
    let bounds_bytes = inner
        .get(pos..bounds_end)
        .ok_or_else(|| "truncated FSPK bounds".to_string())?;
    let bounds: Vec<(f32, f32)> = bounds_bytes
        .chunks_exact(8)
        .map(|c| {
            (
                f32::from_le_bytes(c[0..4].try_into().unwrap()),
                f32::from_le_bytes(c[4..8].try_into().unwrap()),
            )
        })
        .collect();
    pos = bounds_end;

    let lengths_end = pos
        .checked_add(count)
        .ok_or_else(|| "FSPK lengths overflow".to_string())?;
    let lengths = inner
        .get(pos..lengths_end)
        .ok_or_else(|| "truncated FSPK lengths".to_string())?;
    pos = lengths_end;

    let mut series = FxHashMap::with_capacity_and_hasher(count, Default::default());
    for ((symbol, (min, max)), &len) in symbols.into_iter().zip(bounds).zip(lengths) {
        let len = usize::from(len);
        let raw = inner
            .get(pos..pos + len)
            .ok_or_else(|| "truncated FSPK points".to_string())?;
        pos += len;

        let Some((&first, rest)) = raw.split_first() else {
            continue;
        };
        let mut points = Vec::with_capacity(len);
        points.push(first);
        let mut acc = first;
        for &delta in rest {
            acc = acc.wrapping_add(delta);
            points.push(acc);
        }

        let mid = 0.5 * (min + max);
        let rel_range = if min.is_finite() && max.is_finite() && mid > 0.0 {
            ((max - min) / mid).max(0.0)
        } else {
            0.0
        };

        series.insert(
            symbol,
            SparklineSeries {
                points,
                min,
                max,
                rel_range,
            },
        );
    }

    Ok(MarketSparklines {
        updated_at,
        interval_secs: (u64::from(interval_min) * 60).max(60),
        window_points: usize::from(max_points).max(2),
        series,
    })
}

pub async fn fetch_market(
    client: reqwest::Client,
    venue: Venue,
    market: MarketKind,
) -> Result<(MarketSparklines, Option<i64>), String> {
    let url = sparkline_market_url(venue, market);
    let mut resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?;
    let clock_offset_secs = resp
        .headers()
        .get(reqwest::header::DATE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| chrono::DateTime::parse_from_rfc2822(v).ok())
        .map(|server| server.timestamp() - unix_now_secs() as i64);
    let bytes = read_bounded(&mut resp, MAX_MARKET_BYTES).await?;
    Ok((decode_snapshot(&bytes)?, clock_offset_secs))
}

fn sparkline_market_url(venue: Venue, market: MarketKind) -> String {
    let venue_slug = match venue {
        Venue::Binance => "binance",
        Venue::Bybit => "bybit",
        Venue::Okex => "okex",
        Venue::Hyperliquid => "hyperliquid",
        Venue::Mexc => "mexc",
    };
    let market_slug = match market {
        MarketKind::Spot => "spot",
        MarketKind::LinearPerps => "linear",
        MarketKind::InversePerps => "inverse",
    };
    format!("{DATA_ORIGIN}/sparklines/{venue_slug}-{market_slug}.bin")
}
