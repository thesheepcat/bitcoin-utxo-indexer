//! P2: ask bitcoind for the dump (SPEC §9 P2).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;
use time::OffsetDateTime;

use crate::config::Config;
use crate::exit::{code, AppError, AppResult, Phase};
use crate::rpc::{self, RpcClient};
use crate::sidecar::{self, Sidecar, Stage};
use crate::util;
use crate::{bail_app, err};

/// The result of `dumptxoutset` (SPEC §9 P2 step 5), verified against Core
/// 32.1 `WriteUTXOSnapshot` in `src/rpc/blockchain.cpp`.
#[derive(Debug, Clone)]
pub struct DumpOutcome {
    pub snapshot_taken_at: OffsetDateTime,
    pub path: PathBuf,
    pub sidecar_path: PathBuf,
    pub coins_written: u64,
    pub base_hash: String,
    pub base_height: u32,
    pub txoutset_hash: String,
    pub nchaintx: u64,
}

/// The dump file name for a snapshot time: `utxo-<YYYYMMDDTHHMMSSZ>.dat`.
pub fn dump_file_name(snapshot_taken_at: OffsetDateTime) -> String {
    format!("utxo-{}.dat", util::fmt_compact(snapshot_taken_at))
}

/// The path bitcoind writes to while the dump is in progress.
pub fn incomplete_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".incomplete");
    PathBuf::from(s)
}

/// Run P2.
pub async fn run(
    cfg: &Config,
    client: &RpcClient,
    bitcoind_version: &str,
) -> AppResult<DumpOutcome> {
    let snapshot_taken_at = util::now_utc();
    let path = cfg.dump.dir.join(dump_file_name(snapshot_taken_at));
    let incomplete = incomplete_path(&path);

    if path.exists() {
        bail_app!(
            code::DUMP_FAILED,
            Phase::P2,
            "dump file {} already exists; bitcoind refuses to overwrite it",
            path.display()
        );
    }

    tracing::info!(
        phase = "P2",
        path = %path.display(),
        snapshot_taken_at = %util::fmt_rfc3339(snapshot_taken_at),
        "calling dumptxoutset(path, \"latest\") with no RPC timeout"
    );

    let started = std::time::Instant::now();
    let call = client.call_no_timeout(
        "dumptxoutset",
        vec![json!(path.to_string_lossy()), json!("latest")],
    );
    let result = watch_progress(call, &path, &incomplete).await;

    let value = match result {
        Ok(v) => v,
        Err(e) => {
            let msg = e.to_string();
            remove_partial(&path, &incomplete);
            let exit_code = if e.is_auth() {
                code::BITCOIND
            } else {
                code::DUMP_FAILED
            };
            return Err(AppError::new(exit_code, Phase::P2, msg));
        }
    };

    let elapsed = started.elapsed();
    let outcome = parse_result(&value, &path, snapshot_taken_at).inspect_err(|_| {
        remove_partial(&path, &incomplete);
    })?;

    if !outcome.path.exists() {
        remove_partial(&outcome.path, &incomplete);
        bail_app!(
            code::DUMP_FAILED,
            Phase::P2,
            "dumptxoutset reported success but {} does not exist",
            outcome.path.display()
        );
    }
    let size = std::fs::metadata(&outcome.path)
        .map(|m| m.len())
        .unwrap_or(0);

    tracing::info!(
        phase = "P2",
        path = %outcome.path.display(),
        coins_written = outcome.coins_written,
        base_height = outcome.base_height,
        base_hash = %outcome.base_hash,
        txoutset_hash = %outcome.txoutset_hash,
        nchaintx = outcome.nchaintx,
        size = %util::fmt_bytes(size),
        took = %util::fmt_duration(elapsed),
        "dump finished"
    );

    let sc = Sidecar {
        dump_file: outcome.path.clone(),
        snapshot_taken_at: util::fmt_rfc3339(outcome.snapshot_taken_at),
        network: cfg.network().as_str().to_string(),
        bitcoind_version: bitcoind_version.to_string(),
        coins_written: outcome.coins_written,
        base_height: outcome.base_height,
        base_hash: outcome.base_hash.clone(),
        txoutset_hash: outcome.txoutset_hash.clone(),
        nchaintx: outcome.nchaintx,
        block_time: None,
        loaded_rows: None,
        total_sats: None,
        stage: Stage::Dumped,
    };
    sc.write(&outcome.sidecar_path, Phase::P2)?;
    tracing::info!(
        phase = "P2",
        sidecar = %outcome.sidecar_path.display(),
        stage = "dumped",
        "sidecar written"
    );

    Ok(outcome)
}

/// Await the RPC call, logging the growing file every 60 seconds.
async fn watch_progress<F>(
    call: F,
    path: &Path,
    incomplete: &Path,
) -> Result<serde_json::Value, rpc::RpcError>
where
    F: std::future::Future<Output = Result<serde_json::Value, rpc::RpcError>>,
{
    let mut call = std::pin::pin!(call);
    let mut ticker = tokio::time::interval(Duration::from_secs(60));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick fires immediately; skip it.
    ticker.tick().await;
    loop {
        tokio::select! {
            res = &mut call => return res,
            _ = ticker.tick() => {
                let (which, size) = current_size(path, incomplete);
                match size {
                    Some(bytes) => tracing::info!(
                        phase = "P2",
                        file = %which,
                        bytes,
                        size = %util::fmt_bytes(bytes),
                        "dump in progress"
                    ),
                    None => tracing::info!(
                        phase = "P2",
                        "dump in progress (no output file yet; Core hashes the whole UTXO set first)"
                    ),
                }
            }
        }
    }
}

/// The size of `<path>.incomplete` or `<path>`, whichever exists.
fn current_size(path: &Path, incomplete: &Path) -> (String, Option<u64>) {
    if let Ok(m) = std::fs::metadata(incomplete) {
        return (incomplete.display().to_string(), Some(m.len()));
    }
    if let Ok(m) = std::fs::metadata(path) {
        return (path.display().to_string(), Some(m.len()));
    }
    (path.display().to_string(), None)
}

/// `true` when both paths name the same existing file.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn parse_result(
    value: &serde_json::Value,
    expected_path: &Path,
    snapshot_taken_at: OffsetDateTime,
) -> AppResult<DumpOutcome> {
    let field = |name: &str| -> AppResult<&serde_json::Value> {
        value.get(name).ok_or_else(|| {
            err!(
                code::DUMP_FAILED,
                Phase::P2,
                "dumptxoutset result has no {} field",
                name
            )
        })
    };
    let coins_written = rpc::number_as_u64(field("coins_written")?).ok_or_else(|| {
        err!(
            code::DUMP_FAILED,
            Phase::P2,
            "dumptxoutset returned a non-numeric coins_written"
        )
    })?;
    let base_hash = field("base_hash")?
        .as_str()
        .ok_or_else(|| {
            err!(
                code::DUMP_FAILED,
                Phase::P2,
                "dumptxoutset returned a non-string base_hash"
            )
        })?
        .to_ascii_lowercase();
    if base_hash.len() != 64 || !base_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail_app!(
            code::DUMP_FAILED,
            Phase::P2,
            "dumptxoutset returned a malformed base_hash {:?}",
            base_hash
        );
    }
    let base_height = rpc::number_as_u32(field("base_height")?).ok_or_else(|| {
        err!(
            code::DUMP_FAILED,
            Phase::P2,
            "dumptxoutset returned a non-numeric base_height"
        )
    })?;
    let reported_path = field("path")?.as_str().ok_or_else(|| {
        err!(
            code::DUMP_FAILED,
            Phase::P2,
            "dumptxoutset returned a non-string path"
        )
    })?;
    let path = PathBuf::from(reported_path);
    if path != expected_path && !same_file(&path, expected_path) {
        bail_app!(
            code::DUMP_FAILED,
            Phase::P2,
            "dumptxoutset wrote to {} but {} was requested",
            path.display(),
            expected_path.display()
        );
    }
    // Core may normalise the path it echoes back; keep the one we asked for.
    let path = expected_path.to_path_buf();
    let txoutset_hash = field("txoutset_hash")?
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let nchaintx = rpc::number_as_u64(field("nchaintx")?).unwrap_or(0);

    Ok(DumpOutcome {
        snapshot_taken_at,
        sidecar_path: sidecar::sidecar_path(&path),
        path,
        coins_written,
        base_hash,
        base_height,
        txoutset_hash,
        nchaintx,
    })
}

/// Delete `<path>` and `<path>.incomplete` if they exist (SPEC §9 P2 step 6).
pub fn remove_partial(path: &Path, incomplete: &Path) {
    for p in [incomplete, path] {
        match std::fs::remove_file(p) {
            Ok(()) => tracing::info!(
                phase = "P2",
                file = %p.display(),
                "deleted partial dump file"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                phase = "P2",
                file = %p.display(),
                error = %e,
                "cannot delete partial dump file"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(s: &str) -> OffsetDateTime {
        util::parse_rfc3339(s).unwrap()
    }

    #[test]
    fn file_naming() {
        assert_eq!(
            dump_file_name(at("2026-12-13T03:00:00Z")),
            "utxo-20261213T030000Z.dat"
        );
        assert_eq!(
            incomplete_path(Path::new("/d/utxo-20261213T030000Z.dat")),
            PathBuf::from("/d/utxo-20261213T030000Z.dat.incomplete")
        );
    }

    #[test]
    fn result_parsing() {
        let path = Path::new("/var/lib/bitcoind/utxo-dumps/utxo-20261213T030000Z.dat");
        let v = json!({
            "coins_written": 164012345u64,
            "base_hash": "00000000000000000000A1B2C3D4E5F60718293A4B5C6D7E8F90A1B2C3D4E5F6",
            "base_height": 980123,
            "path": path.to_string_lossy(),
            "txoutset_hash": "ABCD",
            "nchaintx": 1234567890u64,
        });
        let out = parse_result(&v, path, at("2026-12-13T03:00:00Z")).unwrap();
        assert_eq!(out.coins_written, 164_012_345);
        assert_eq!(out.base_height, 980_123);
        assert_eq!(
            out.base_hash,
            "00000000000000000000a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f6"
        );
        assert_eq!(out.txoutset_hash, "abcd");
        assert_eq!(out.nchaintx, 1_234_567_890);
        assert_eq!(out.path, path);
        assert_eq!(
            out.sidecar_path,
            PathBuf::from("/var/lib/bitcoind/utxo-dumps/utxo-20261213T030000Z.json")
        );
    }

    #[test]
    fn result_parsing_rejects_bad_fields() {
        let path = Path::new("/d/utxo-20261213T030000Z.dat");
        let good = json!({
            "coins_written": 1u64,
            "base_hash": "0".repeat(64),
            "base_height": 1,
            "path": path.to_string_lossy(),
            "txoutset_hash": "ab",
            "nchaintx": 1u64,
        });
        parse_result(&good, path, at("2026-12-13T03:00:00Z")).unwrap();

        for drop_field in [
            "coins_written",
            "base_hash",
            "base_height",
            "path",
            "txoutset_hash",
            "nchaintx",
        ] {
            let mut v = good.clone();
            v.as_object_mut().unwrap().remove(drop_field);
            let e = parse_result(&v, path, at("2026-12-13T03:00:00Z")).unwrap_err();
            assert_eq!(e.code, code::DUMP_FAILED, "{}", drop_field);
            assert!(e.message.contains(drop_field), "{}", e);
        }

        // A short base_hash.
        let mut v = good.clone();
        v["base_hash"] = json!("abcd");
        assert!(parse_result(&v, path, at("2026-12-13T03:00:00Z")).is_err());

        // A non-hex base_hash.
        let mut v = good.clone();
        v["base_hash"] = json!("z".repeat(64));
        assert!(parse_result(&v, path, at("2026-12-13T03:00:00Z")).is_err());

        // A different path than requested.
        let mut v = good.clone();
        v["path"] = json!("/elsewhere/utxo.dat");
        let e = parse_result(&v, path, at("2026-12-13T03:00:00Z")).unwrap_err();
        assert!(e.message.contains("was requested"), "{}", e);
    }

    #[test]
    fn progress_reports_the_incomplete_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-20260101T000000Z.dat");
        let inc = incomplete_path(&path);
        assert_eq!(current_size(&path, &inc).1, None);
        std::fs::write(&inc, vec![0u8; 100]).unwrap();
        let (which, size) = current_size(&path, &inc);
        assert_eq!(size, Some(100));
        assert!(which.ends_with(".incomplete"));
        std::fs::write(&path, vec![0u8; 7]).unwrap();
        // While both exist the in-progress file is the interesting one.
        assert_eq!(current_size(&path, &inc).1, Some(100));
        std::fs::remove_file(&inc).unwrap();
        let (which, size) = current_size(&path, &inc);
        assert_eq!(size, Some(7));
        assert!(which.ends_with(".dat"));
    }

    #[test]
    fn partial_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("utxo-20260101T000000Z.dat");
        let inc = incomplete_path(&path);
        std::fs::write(&path, b"a").unwrap();
        std::fs::write(&inc, b"b").unwrap();
        remove_partial(&path, &inc);
        assert!(!path.exists());
        assert!(!inc.exists());
        // Removing again is harmless.
        remove_partial(&path, &inc);
    }
}
