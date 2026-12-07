//! P7: swap the new table in, in one retried transaction (SPEC §9 P7).

use std::time::{Duration, Instant};

use crate::bail_app;
use crate::config::Config;
use crate::db;
use crate::exit::{code, AppResult, Phase};
use crate::util;

/// How long to wait between attempts after a lock timeout (SPEC §9 P7).
pub const RETRY_DELAY: Duration = Duration::from_secs(15);

/// PostgreSQL's `lock_not_available` SQLSTATE.
const LOCK_NOT_AVAILABLE: &str = "55P03";

/// The values written into `utxoset.snapshot_info`.
#[derive(Debug, Clone)]
pub struct SnapshotInfo {
    /// RFC 3339, UTC.
    pub snapshot_taken_at: String,
    pub block_height: i32,
    /// Lowercase hex in display byte order.
    pub block_hash: String,
    /// RFC 3339, UTC.
    pub block_time: String,
    pub utxo_count: i64,
    pub total_sats: i64,
    pub bitcoind_version: String,
}

/// Run P7. The commit makes the new snapshot live for every client at once.
pub async fn run(cfg: &Config, info: &SnapshotInfo) -> AppResult<Duration> {
    let started = Instant::now();
    let deadline = started + Duration::from_secs(cfg.database.swap_max_wait_minutes * 60);
    let mut attempt = 0u32;

    loop {
        attempt += 1;
        tracing::info!(
            phase = "P7",
            attempt,
            lock_timeout_s = cfg.database.swap_lock_timeout_s,
            "swapping utxoset_staging.utxos into utxoset"
        );
        match attempt_swap(cfg, info).await {
            Ok(()) => {
                let took = started.elapsed();
                tracing::info!(
                    phase = "P7",
                    attempt,
                    took = %util::fmt_duration(took),
                    block_height = info.block_height,
                    utxo_count = info.utxo_count,
                    "swap committed; the new snapshot is live"
                );
                return Ok(took);
            }
            Err(SwapError::LockTimeout(message)) => {
                tracing::warn!(
                    phase = "P7",
                    attempt,
                    error = %message,
                    "clients are still reading utxoset.utxos; rolled back"
                );
                if Instant::now() + RETRY_DELAY >= deadline {
                    bail_app!(
                        code::SWAP_GAVE_UP,
                        Phase::P7,
                        "gave up swapping after {} minute(s) and {} attempt(s): clients keep \
                         holding utxoset.utxos. The staging table and its sidecar are kept; \
                         run `utxoset-snapshot swap` to finish the job later.",
                        cfg.database.swap_max_wait_minutes,
                        attempt
                    );
                }
                tracing::info!(
                    phase = "P7",
                    attempt,
                    wait_s = RETRY_DELAY.as_secs(),
                    "waiting before the next attempt"
                );
                tokio::time::sleep(RETRY_DELAY).await;
            }
            Err(SwapError::Fatal(e)) => return Err(e),
        }
    }
}

enum SwapError {
    LockTimeout(String),
    Fatal(crate::exit::AppError),
}

async fn attempt_swap(cfg: &Config, info: &SnapshotInfo) -> Result<(), SwapError> {
    let mut handle = db::connect(cfg, &cfg.database.user, Phase::P7)
        .await
        .map_err(SwapError::Fatal)?;
    let tx = handle.client.transaction().await.map_err(|e| {
        SwapError::Fatal(db::db_err(
            code::DATABASE,
            Phase::P7,
            "cannot begin the swap transaction",
            &e,
        ))
    })?;

    // `SET LOCAL` cannot take a bind parameter; the value is a validated
    // unsigned integer from the config.
    let set_local = format!(
        "SET LOCAL lock_timeout = '{}s'",
        cfg.database.swap_lock_timeout_s
    );
    tx.batch_execute(&set_local).await.map_err(|e| {
        SwapError::Fatal(db::db_err(
            code::DATABASE,
            Phase::P7,
            "cannot set lock_timeout",
            &e,
        ))
    })?;

    if let Err(e) = tx.batch_execute(db::sql::SWAP_DDL).await {
        if is_lock_timeout(&e) {
            return Err(SwapError::LockTimeout(describe(&e)));
        }
        return Err(SwapError::Fatal(db::db_err(
            code::DATABASE,
            Phase::P7,
            "the swap statements failed",
            &e,
        )));
    }

    if let Err(e) = tx
        .execute(
            db::sql::SNAPSHOT_INFO_UPSERT,
            &[
                &info.snapshot_taken_at,
                &info.block_height,
                &info.block_hash,
                &info.block_time,
                &info.utxo_count,
                &info.total_sats,
                &info.bitcoind_version,
            ],
        )
        .await
    {
        if is_lock_timeout(&e) {
            return Err(SwapError::LockTimeout(describe(&e)));
        }
        return Err(SwapError::Fatal(db::db_err(
            code::DATABASE,
            Phase::P7,
            "cannot update utxoset.snapshot_info",
            &e,
        )));
    }

    if let Err(e) = tx.commit().await {
        if is_lock_timeout(&e) {
            return Err(SwapError::LockTimeout(describe(&e)));
        }
        return Err(SwapError::Fatal(db::db_err(
            code::DATABASE,
            Phase::P7,
            "cannot commit the swap transaction",
            &e,
        )));
    }
    Ok(())
}

fn is_lock_timeout(e: &tokio_postgres::Error) -> bool {
    e.as_db_error()
        .map(|d| d.code().code() == LOCK_NOT_AVAILABLE)
        .unwrap_or(false)
}

fn describe(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(d) => format!("{} (SQLSTATE {})", d.message(), d.code().code()),
        None => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_the_spec() {
        assert_eq!(RETRY_DELAY, Duration::from_secs(15));
        assert_eq!(LOCK_NOT_AVAILABLE, "55P03");
    }

    #[test]
    fn snapshot_info_is_built_from_display_order_values() {
        let info = SnapshotInfo {
            snapshot_taken_at: "2026-12-13T03:00:00Z".to_string(),
            block_height: 980_123,
            block_hash: "0".repeat(64),
            block_time: "2026-12-13T02:51:12Z".to_string(),
            utxo_count: 164_012_345,
            total_sats: 1_987_654_321_000_000,
            bitcoind_version: "/Satoshi:32.1.0/".to_string(),
        };
        assert_eq!(info.block_hash.len(), 64);
        assert_eq!(info.block_hash, info.block_hash.to_lowercase());
    }
}
