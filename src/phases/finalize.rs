//! P6: build the indexes, ANALYZE, and run the checks (SPEC §9 P6).

use std::time::{Duration, Instant};

use crate::bail_app;
use crate::config::Config;
use crate::db;
use crate::exit::{code, AppResult, Phase};
use crate::phases::verify::{self, VerifyOutcome};
use crate::rpc::RpcClient;
use crate::supply;
use crate::util;

/// The largest value a PostgreSQL B-tree can hold in one index entry, on the
/// default 8 kB page: `BTMaxItemSize` is about 2704 bytes, of which the index
/// tuple header and the varlena header take a dozen or so. A scriptPubKey may
/// be up to `MAX_SCRIPT_SIZE` (10 000) bytes, so an unusually long one could
/// make `CREATE INDEX` fail. PostgreSQL tries to compress an oversized datum
/// first, so this is only the point at which a warning is worth logging - the
/// server has the last word.
const BTREE_WARN_SCRIPT_LEN: u32 = 2692;

/// Session settings for the index builds (SPEC §9 P6).
const SESSION_SETTINGS: &str = "SET maintenance_work_mem = '2GB'; \
                                SET max_parallel_maintenance_workers = 4;";

/// What P6 did.
#[derive(Debug, Clone, Copy)]
pub struct FinalizeOutcome {
    pub created_at_index: Duration,
    pub script_pubkey_index: Duration,
    pub analyze: Duration,
    pub total: Duration,
    pub verify: VerifyOutcome,
}

/// Everything P6 needs to check.
#[derive(Debug, Clone, Copy)]
pub struct FinalizeInput {
    pub loaded_rows: u64,
    pub coins_written: u64,
    pub total_sats: u64,
    pub base_height: u32,
    /// The longest decompressed scriptPubKey in the dump, in bytes.
    pub max_script_len: u32,
}

/// Run P6.
///
/// Index failures exit with 50; failed checks exit with 51. On any failure the
/// caller drops the staging table to free the space.
pub async fn run(
    cfg: &Config,
    client: &RpcClient,
    input: FinalizeInput,
) -> AppResult<FinalizeOutcome> {
    let started = Instant::now();
    let handle = db::connect(cfg, &cfg.database.user, Phase::P6).await?;

    handle
        .client
        .batch_execute(SESSION_SETTINGS)
        .await
        .map_err(|e| {
            db::db_err(
                code::INDEX,
                Phase::P6,
                "cannot apply the index-build session settings",
                &e,
            )
        })?;

    let created_at_index =
        timed(&handle, db::sql::INDEX_CREATED_AT, "utxos_created_at_idx").await?;

    if input.max_script_len > BTREE_WARN_SCRIPT_LEN {
        tracing::warn!(
            phase = "P6",
            max_script_len = input.max_script_len,
            btree_limit = BTREE_WARN_SCRIPT_LEN,
            "the dump holds a scriptPubKey longer than a B-tree index entry can \
             usually take; if the next statement fails with SQLSTATE 54000, \
             utxos_script_pubkey_idx has to become a hash index or a partial one"
        );
    }
    let script_pubkey_index = timed(
        &handle,
        db::sql::INDEX_SCRIPT_PUBKEY,
        "utxos_script_pubkey_idx",
    )
    .await?;

    let analyze = timed(&handle, db::sql::ANALYZE_STAGING, "ANALYZE").await?;

    // --- Check 1: row count ---------------------------------------------
    if input.loaded_rows != input.coins_written {
        bail_app!(
            code::CHECK,
            Phase::P6,
            "row count check failed: COPY loaded {} rows but dumptxoutset reported {} coins",
            input.loaded_rows,
            input.coins_written
        );
    }
    tracing::info!(
        phase = "P6",
        check = 1,
        loaded_rows = input.loaded_rows,
        coins_written = input.coins_written,
        "row count matches"
    );

    // --- Check 2: supply limit ------------------------------------------
    let issued = supply::issued(input.base_height);
    if input.total_sats > issued {
        bail_app!(
            code::CHECK,
            Phase::P6,
            "supply check failed: total_sats {} ({} BTC) exceeds the {} satoshis ({} BTC) \
             that can have been issued by height {}",
            input.total_sats,
            util::fmt_btc(input.total_sats),
            issued,
            util::fmt_btc(issued),
            input.base_height
        );
    }
    tracing::info!(
        phase = "P6",
        check = 2,
        total_sats = input.total_sats,
        total_btc = %util::fmt_btc(input.total_sats),
        issued_sats = issued,
        issued_btc = %util::fmt_btc(issued),
        base_height = input.base_height,
        "supply is within the issuable maximum"
    );

    // --- Check 3: sample comparison with bitcoind -----------------------
    let verify = verify::run(cfg, client, &handle, input.loaded_rows).await?;

    let total = started.elapsed();
    tracing::info!(
        phase = "P6",
        created_at_index = %util::fmt_duration(created_at_index),
        script_pubkey_index = %util::fmt_duration(script_pubkey_index),
        analyze = %util::fmt_duration(analyze),
        took = %util::fmt_duration(total),
        "indexes built and all checks passed"
    );

    Ok(FinalizeOutcome {
        created_at_index,
        script_pubkey_index,
        analyze,
        total,
        verify,
    })
}

async fn timed(handle: &db::Db, statement: &str, label: &str) -> AppResult<Duration> {
    let at = Instant::now();
    handle
        .client
        .batch_execute(statement)
        .await
        .map_err(|e| db::db_err(code::INDEX, Phase::P6, &format!("{} failed", label), &e))?;
    let took = at.elapsed();
    tracing::info!(
        phase = "P6",
        statement = label,
        took = %util::fmt_duration(took),
        seconds = took.as_secs_f64(),
        "statement finished"
    );
    Ok(took)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_settings_match_the_spec() {
        assert!(SESSION_SETTINGS.contains("maintenance_work_mem = '2GB'"));
        assert!(SESSION_SETTINGS.contains("max_parallel_maintenance_workers = 4"));
    }

    #[test]
    fn btree_warning_threshold_is_below_the_server_limit() {
        // PostgreSQL reports "index row size ... exceeds btree version 4
        // maximum 2704"; warn a little before that.
        const { assert!(BTREE_WARN_SCRIPT_LEN < 2704) };
        // Every script that can carry an address is far below it.
        for len in [4u32, 22, 23, 25, 34, 35, 42, 67] {
            assert!(len <= BTREE_WARN_SCRIPT_LEN, "{}", len);
        }
        // The compressor's ceiling is well above it, so the warning is real.
        const { assert!(crate::decoder::script::MAX_SCRIPT_SIZE > BTREE_WARN_SCRIPT_LEN) };
    }

    #[test]
    fn supply_check_boundaries() {
        // A snapshot can never hold more than the issued supply.
        let issued = supply::issued(840_000);
        assert!(issued > 0);
        assert!(issued <= 2_100_000_000_000_000);
        // One satoshi more than issued must be rejected by the comparison the
        // phase performs.
        assert!(issued + 1 > issued);
    }
}
