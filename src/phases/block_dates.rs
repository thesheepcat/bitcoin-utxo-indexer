//! P3: fetch every block's header time into memory (SPEC §9 P3).
//!
//! Nothing from this phase is stored in the database except `created_at` in
//! each row and `snapshot_info.block_time`.

use std::sync::Arc;

use serde_json::json;

use crate::exit::{code, AppError, AppResult, Phase};
use crate::rpc::{self, Request, RpcClient};
use crate::util;
use crate::{bail_app, err};

/// How many requests go into one HTTP batch (SPEC §9 P3 step 1).
pub const BATCH: usize = 1000;

/// Block header times, indexed by height.
#[derive(Debug)]
pub struct BlockDates {
    times: Vec<u32>,
}

impl BlockDates {
    /// Build a table directly from a list of header times. Test-only: at run
    /// time the times always come from bitcoind.
    #[cfg(test)]
    pub fn from_times(times: Vec<u32>) -> BlockDates {
        BlockDates { times }
    }

    pub fn len(&self) -> usize {
        self.times.len()
    }

    #[allow(dead_code)] // the companion of `len`
    pub fn is_empty(&self) -> bool {
        self.times.is_empty()
    }

    /// The header time of the block at `height`.
    #[inline]
    pub fn get(&self, height: u32) -> Option<u32> {
        self.times.get(height as usize).copied()
    }

    /// Approximate memory use, for the log line.
    pub fn bytes(&self) -> u64 {
        (self.times.len() * std::mem::size_of::<u32>()) as u64
    }
}

/// Run P3 for heights `0..=base_height`.
///
/// The two passes are interleaved one batch at a time, so only the current
/// batch of block hashes is held in memory; the result is a `Vec<u32>` of Unix
/// timestamps indexed by height (about 4 MB on mainnet).
///
/// Fails with exit code 31 when the chain changed during the run: the hash at
/// `base_height` must still be `base_hash`, and no height may be out of range.
pub async fn run(
    client: &RpcClient,
    base_height: u32,
    base_hash: &str,
) -> AppResult<(Arc<BlockDates>, u32)> {
    let started = std::time::Instant::now();
    let total = base_height as usize + 1;
    let mut times: Vec<u32> = Vec::with_capacity(total);
    let mut last_hash = String::new();

    while times.len() < total {
        let from = times.len() as u32;
        let count = BATCH.min(total - times.len());

        // Pass 1: the hashes of this batch of heights.
        let requests: Vec<Request> = (0..count)
            .map(|i| Request::new("getblockhash", vec![json!(from + i as u32)]))
            .collect();
        let results = client
            .batch(&requests)
            .await
            .map_err(|e| AppError::new(code::BITCOIND, Phase::P3, e.to_string()))?;
        let mut hashes: Vec<String> = Vec::with_capacity(count);
        for (i, res) in results.into_iter().enumerate() {
            let h = from + i as u32;
            let value = res.map_err(|e| chain_changed_or_rpc(e, h))?;
            let hash = value.as_str().ok_or_else(|| {
                err!(
                    code::BITCOIND,
                    Phase::P3,
                    "getblockhash({}) returned a non-string result",
                    h
                )
            })?;
            hashes.push(hash.to_ascii_lowercase());
        }

        // Pass 2: the header time of each of those blocks.
        let requests: Vec<Request> = hashes
            .iter()
            .map(|hash| Request::new("getblockheader", vec![json!(hash), json!(true)]))
            .collect();
        let results = client
            .batch(&requests)
            .await
            .map_err(|e| AppError::new(code::BITCOIND, Phase::P3, e.to_string()))?;
        for (i, res) in results.into_iter().enumerate() {
            let h = from + i as u32;
            let value = res.map_err(|e| chain_changed_or_rpc(e, h))?;
            let time = rpc::number_as_u32(&value["time"]).ok_or_else(|| {
                err!(
                    code::BITCOIND,
                    Phase::P3,
                    "getblockheader for height {} returned no numeric time",
                    h
                )
            })?;
            // Guard against a reorg between the two passes.
            let reported = rpc::number_as_u32(&value["height"]);
            if reported != Some(h) {
                bail_app!(
                    code::CHAIN_CHANGED,
                    Phase::P3,
                    "the chain changed during the run: the header of {} reports height {:?}, expected {}",
                    hashes[i],
                    reported,
                    h
                );
            }
            times.push(time);
        }

        last_hash = hashes.pop().unwrap_or_default();
        if times.len() % 100_000 == 0 || times.len() == total {
            tracing::debug!(
                phase = "P3",
                fetched = times.len(),
                total,
                "block dates fetched"
            );
        }
    }

    // Consistency: the hash at base_height must still be base_hash.
    if !last_hash.eq_ignore_ascii_case(base_hash) {
        bail_app!(
            code::CHAIN_CHANGED,
            Phase::P3,
            "the chain changed during the run: block {} is now {} but the dump's base_hash is {}",
            base_height,
            last_hash,
            base_hash
        );
    }

    if times.len() != total {
        bail_app!(
            code::CHAIN_CHANGED,
            Phase::P3,
            "fetched {} block times but expected {}",
            times.len(),
            total
        );
    }
    let block_time = times[base_height as usize];
    let dates = BlockDates { times };

    tracing::info!(
        phase = "P3",
        count = dates.len(),
        base_height,
        base_hash = %base_hash,
        block_time,
        block_time_utc = %util::from_unix_secs(i64::from(block_time))
            .map(util::fmt_rfc3339)
            .unwrap_or_else(|| "?".to_string()),
        memory = %util::fmt_bytes(dates.bytes()),
        took = %util::fmt_duration(started.elapsed()),
        "block dates fetched and the base hash still matches"
    );

    Ok((Arc::new(dates), block_time))
}

/// `getblockhash`/`getblockheader` failing for a height inside the dump's
/// range means the chain moved under us (SPEC §9 P3 step 3).
fn chain_changed_or_rpc(e: rpc::RpcError, height: u32) -> AppError {
    // RPC_INVALID_PARAMETER (-8) is what Core returns for a height out of
    // range, and RPC_INVALID_ADDRESS_OR_KEY (-5) for an unknown block.
    match e.rpc_code() {
        Some(-8) | Some(-5) => AppError::new(
            code::CHAIN_CHANGED,
            Phase::P3,
            format!(
                "the chain changed during the run: height {} is no longer available ({})",
                height, e
            ),
        ),
        _ if e.is_auth() => AppError::new(code::BITCOIND, Phase::P3, e.to_string()),
        _ => AppError::new(code::BITCOIND, Phase::P3, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_and_bounds() {
        let d = BlockDates {
            times: vec![1_231_006_505, 1_231_469_665, 1_231_469_744],
        };
        assert_eq!(d.len(), 3);
        assert!(!d.is_empty());
        assert_eq!(d.get(0), Some(1_231_006_505));
        assert_eq!(d.get(2), Some(1_231_469_744));
        assert_eq!(d.get(3), None);
        assert_eq!(d.get(u32::MAX), None);
        assert_eq!(d.bytes(), 12);
    }

    #[test]
    fn out_of_range_rpc_errors_become_exit_31() {
        let e = chain_changed_or_rpc(
            rpc::RpcError::Rpc {
                method: "getblockhash".to_string(),
                code: -8,
                message: "Block height out of range".to_string(),
            },
            980_124,
        );
        assert_eq!(e.code, code::CHAIN_CHANGED);
        assert_eq!(e.phase, Phase::P3);

        let e = chain_changed_or_rpc(
            rpc::RpcError::Rpc {
                method: "getblockheader".to_string(),
                code: -5,
                message: "Block not found".to_string(),
            },
            10,
        );
        assert_eq!(e.code, code::CHAIN_CHANGED);
    }

    #[test]
    fn other_rpc_errors_stay_exit_21() {
        let e = chain_changed_or_rpc(
            rpc::RpcError::Transport {
                method: "getblockhash".to_string(),
                message: "connection refused".to_string(),
            },
            1,
        );
        assert_eq!(e.code, code::BITCOIND);
        let e = chain_changed_or_rpc(
            rpc::RpcError::Auth {
                method: "getblockhash".to_string(),
            },
            1,
        );
        assert_eq!(e.code, code::BITCOIND);
    }

    #[test]
    fn batch_size_matches_the_spec() {
        assert_eq!(BATCH, 1000);
    }
}
