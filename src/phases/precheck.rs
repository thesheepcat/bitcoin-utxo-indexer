//! P1: pre-checks (SPEC §9 P1).
//!
//! Checks 1-3 (lock, config, logging) happen before this module runs, because
//! they are what makes logging possible at all. Checks 4-11 are here.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::db::{self, SchemaState};
use crate::exit::{code, AppError, AppResult, Phase};
use crate::rpc::{self, RpcClient};
use crate::util;
use crate::{bail_app, err};

/// The lowest accepted bitcoind version: 28.0 (SPEC §9 P1 check 4).
pub const MIN_BITCOIND_VERSION: u64 = 280_000;

/// How the pre-checks should behave for the command being run.
#[derive(Debug, Clone)]
pub struct Options {
    /// `check`: report instead of changing anything.
    pub read_only: bool,
    /// Dump files and sidecars that must not be treated as leftovers
    /// (`load --file` keeps its own).
    pub keep_files: Vec<PathBuf>,
    /// `false` for `load --file`, which writes no new dump.
    pub need_dump_space: bool,
}

impl Options {
    /// Options for a full `run`.
    pub fn for_run() -> Options {
        Options {
            read_only: false,
            keep_files: Vec::new(),
            need_dump_space: true,
        }
    }

    /// Options for `check`.
    pub fn for_check() -> Options {
        Options {
            read_only: true,
            keep_files: Vec::new(),
            need_dump_space: true,
        }
    }

    /// Options for `load --file`: keep that dump and its sidecar, and do not
    /// require room for a new dump.
    pub fn for_load(dump_file: &Path) -> Options {
        Options {
            read_only: false,
            keep_files: vec![
                dump_file.to_path_buf(),
                crate::sidecar::sidecar_path(dump_file),
            ],
            need_dump_space: false,
        }
    }
}

/// What the pre-checks found.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// `getnetworkinfo.subversion`, e.g. `/Satoshi:32.1.0/`.
    pub bitcoind_subversion: String,
    pub bitcoind_version: u64,
    pub chain: String,
    pub blocks: u64,
    pub headers: u64,
    pub initial_block_download: bool,
    pub synced: bool,
    pub schema: SchemaState,
    /// Leftover files found (removed unless `read_only`).
    pub leftovers: Vec<PathBuf>,
    pub leftover_bytes: u64,
    pub staging_table_existed: bool,
    pub dump_dir_free_bytes: u64,
    pub db_fs_free_bytes: u64,
    pub same_filesystem: bool,
}

/// Run pre-checks 4-11.
pub async fn run(cfg: &Config, client: &RpcClient, opts: &Options) -> AppResult<Outcome> {
    // --- Check 4: bitcoind reachable and recent enough -------------------
    let netinfo = client
        .call("getnetworkinfo", vec![])
        .await
        .map_err(|e| rpc_error(code::BITCOIND, e))?;
    let version = rpc::number_as_u64(&netinfo["version"]).ok_or_else(|| {
        err!(
            code::BITCOIND,
            Phase::P1,
            "getnetworkinfo returned no numeric version field"
        )
    })?;
    let subversion = netinfo["subversion"]
        .as_str()
        .ok_or_else(|| {
            err!(
                code::BITCOIND,
                Phase::P1,
                "getnetworkinfo returned no subversion field"
            )
        })?
        .to_string();
    if version < MIN_BITCOIND_VERSION {
        bail_app!(
            code::BITCOIND,
            Phase::P1,
            "bitcoind version {} ({}) is too old: {} (28.0) or newer is required",
            version,
            subversion,
            MIN_BITCOIND_VERSION
        );
    }
    tracing::info!(
        phase = "P1",
        check = 4,
        version,
        subversion = %subversion,
        "bitcoind is reachable and recent enough"
    );

    // --- Check 5: correct network ---------------------------------------
    let chaininfo = client
        .call("getblockchaininfo", vec![])
        .await
        .map_err(|e| rpc_error(code::BITCOIND, e))?;
    let chain = chaininfo["chain"]
        .as_str()
        .ok_or_else(|| {
            err!(
                code::BITCOIND,
                Phase::P1,
                "getblockchaininfo returned no chain field"
            )
        })?
        .to_string();
    let want = cfg.network().chain_name();
    if chain != want {
        bail_app!(
            code::WRONG_NETWORK,
            Phase::P1,
            "bitcoind is on chain {:?} but the config says {:?}",
            chain,
            want
        );
    }
    tracing::info!(phase = "P1", check = 5, chain = %chain, "network matches the config");

    // --- Check 6: node synced -------------------------------------------
    let sync = wait_for_sync(cfg, client, opts.read_only).await?;
    let mut outcome = Outcome {
        bitcoind_subversion: subversion,
        bitcoind_version: version,
        chain,
        blocks: sync.blocks,
        headers: sync.headers,
        initial_block_download: sync.ibd,
        synced: sync.synced,
        schema: SchemaState {
            server_version_num: 0,
            has_schema_utxoset: false,
            has_schema_staging: false,
            has_snapshot_info: false,
            has_staging_table: false,
        },
        leftovers: Vec::new(),
        leftover_bytes: 0,
        staging_table_existed: false,
        dump_dir_free_bytes: 0,
        db_fs_free_bytes: 0,
        same_filesystem: false,
    };

    // --- Check 7: PostgreSQL reachable and initialised -------------------
    let handle = db::connect(cfg, &cfg.database.user, Phase::P1).await?;
    let state = db::schema_state(&handle, Phase::P1).await?;
    outcome.schema = state;
    outcome.staging_table_existed = state.has_staging_table;
    if state.server_version_num < db::MIN_SERVER_VERSION_NUM {
        bail_app!(
            code::DATABASE,
            Phase::P1,
            "PostgreSQL server_version_num {} is too old: {} (18) or newer is required",
            state.server_version_num,
            db::MIN_SERVER_VERSION_NUM
        );
    }
    if !state.initialised() {
        bail_app!(
            code::DATABASE,
            Phase::P1,
            "the database is not initialised (missing: {}) - run `utxoset-snapshot init-db`",
            state.missing().join(", ")
        );
    }
    tracing::info!(
        phase = "P1",
        check = 7,
        target = %db::target(cfg, &cfg.database.user),
        server_version_num = state.server_version_num,
        "PostgreSQL is reachable and initialised"
    );

    // --- Check 8: remove leftovers --------------------------------------
    let (leftovers, bytes) = find_leftovers(&cfg.dump.dir, &opts.keep_files)?;
    outcome.leftover_bytes = bytes;
    if opts.read_only {
        if leftovers.is_empty() && !state.has_staging_table {
            tracing::info!(phase = "P1", check = 8, "no leftovers");
        } else {
            for p in &leftovers {
                tracing::warn!(phase = "P1", check = 8, file = %p.display(), "leftover dump file");
            }
            if state.has_staging_table {
                tracing::warn!(
                    phase = "P1",
                    check = 8,
                    "leftover staging table utxoset_staging.utxos"
                );
            }
            tracing::warn!(
                phase = "P1",
                check = 8,
                files = leftovers.len(),
                bytes,
                freeable = %util::fmt_bytes(bytes),
                "leftovers found (not removed: read-only check)"
            );
        }
        outcome.leftovers = leftovers;
    } else {
        for p in &leftovers {
            std::fs::remove_file(p).map_err(|e| {
                err!(
                    code::DUMP_DIR,
                    Phase::P1,
                    "cannot delete leftover file {}: {}",
                    p.display(),
                    e
                )
            })?;
            tracing::info!(phase = "P1", check = 8, file = %p.display(), "deleted leftover file");
        }
        handle
            .client
            .batch_execute(db::sql::DROP_STAGING)
            .await
            .map_err(|e| {
                db::db_err(
                    code::DATABASE,
                    Phase::P1,
                    "cannot drop the leftover staging table",
                    &e,
                )
            })?;
        tracing::info!(
            phase = "P1",
            check = 8,
            files = leftovers.len(),
            bytes,
            freed = %util::fmt_bytes(bytes),
            staging_table_dropped = state.has_staging_table,
            "leftovers removed"
        );
        outcome.leftovers = leftovers;
    }
    drop(handle);

    // --- Check 9: dump folder usable ------------------------------------
    check_dump_dir(&cfg.dump.dir, opts.read_only)?;
    tracing::info!(
        phase = "P1",
        check = 9,
        dir = %cfg.dump.dir.display(),
        "dump folder is usable"
    );

    // --- Checks 10 and 11: disk space -----------------------------------
    let dump_free = util::free_bytes(&cfg.dump.dir).map_err(|e| {
        err!(
            code::DISK_DUMP,
            Phase::P1,
            "cannot check free space on {}: {}",
            cfg.dump.dir.display(),
            e
        )
    })?;
    outcome.dump_dir_free_bytes = dump_free;
    let dump_need = util::gb_to_bytes(cfg.dump.min_free_gb);
    if opts.need_dump_space && dump_free < dump_need {
        bail_app!(
            code::DISK_DUMP,
            Phase::P1,
            "only {} free on {} but dump.min_free_gb requires {}",
            util::fmt_bytes(dump_free),
            cfg.dump.dir.display(),
            util::fmt_bytes(dump_need)
        );
    }
    tracing::info!(
        phase = "P1",
        check = 10,
        free = %util::fmt_bytes(dump_free),
        required = %util::fmt_bytes(if opts.need_dump_space { dump_need } else { 0 }),
        "disk space for the dump"
    );

    let db_free = util::free_bytes(&cfg.database.data_fs_path).map_err(|e| {
        err!(
            code::DISK_DB,
            Phase::P1,
            "cannot check free space on {}: {}",
            cfg.database.data_fs_path.display(),
            e
        )
    })?;
    outcome.db_fs_free_bytes = db_free;
    let same = util::same_filesystem(&cfg.dump.dir, &cfg.database.data_fs_path).map_err(|e| {
        err!(
            code::DISK_DB,
            Phase::P1,
            "cannot compare the filesystems of {} and {}: {}",
            cfg.dump.dir.display(),
            cfg.database.data_fs_path.display(),
            e
        )
    })?;
    outcome.same_filesystem = same;
    let mut db_need = util::gb_to_bytes(cfg.database.min_free_gb);
    if same && opts.need_dump_space {
        db_need = db_need.saturating_add(dump_need);
    }
    if db_free < db_need {
        bail_app!(
            code::DISK_DB,
            Phase::P1,
            "only {} free on {} but {} is required{}",
            util::fmt_bytes(db_free),
            cfg.database.data_fs_path.display(),
            util::fmt_bytes(db_need),
            if same {
                " (the dump folder is on the same filesystem, so both reservations apply)"
            } else {
                ""
            }
        );
    }
    tracing::info!(
        phase = "P1",
        check = 11,
        free = %util::fmt_bytes(db_free),
        required = %util::fmt_bytes(db_need),
        same_filesystem = same,
        "disk space for the database"
    );

    Ok(outcome)
}

#[derive(Debug, Clone, Copy)]
struct SyncState {
    blocks: u64,
    headers: u64,
    ibd: bool,
    synced: bool,
}

/// Check 6: `initialblockdownload == false` and `blocks == headers`, retried
/// every 60 s for up to `sync_wait_minutes`.
async fn wait_for_sync(cfg: &Config, client: &RpcClient, read_only: bool) -> AppResult<SyncState> {
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(cfg.bitcoind.sync_wait_minutes * 60);
    let mut waited_secs = 0u64;
    loop {
        let info = client
            .call("getblockchaininfo", vec![])
            .await
            .map_err(|e| rpc_error(code::BITCOIND, e))?;
        let blocks = rpc::number_as_u64(&info["blocks"]).ok_or_else(|| {
            err!(
                code::BITCOIND,
                Phase::P1,
                "getblockchaininfo returned no numeric blocks field"
            )
        })?;
        let headers = rpc::number_as_u64(&info["headers"]).ok_or_else(|| {
            err!(
                code::BITCOIND,
                Phase::P1,
                "getblockchaininfo returned no numeric headers field"
            )
        })?;
        let ibd = info["initialblockdownload"].as_bool().ok_or_else(|| {
            err!(
                code::BITCOIND,
                Phase::P1,
                "getblockchaininfo returned no initialblockdownload field"
            )
        })?;
        let synced = !ibd && blocks == headers;
        let state = SyncState {
            blocks,
            headers,
            ibd,
            synced,
        };
        if synced {
            tracing::info!(
                phase = "P1",
                check = 6,
                blocks,
                headers,
                waited_secs,
                "node is synced"
            );
            return Ok(state);
        }
        if read_only {
            tracing::warn!(
                phase = "P1",
                check = 6,
                blocks,
                headers,
                initialblockdownload = ibd,
                "node is not synced (no waiting in `check`)"
            );
            return Ok(state);
        }
        if std::time::Instant::now() >= deadline {
            bail_app!(
                code::NOT_SYNCED,
                Phase::P1,
                "node is still not synced after {} minute(s) (blocks {}, headers {}, initialblockdownload {}) - skipping this run",
                cfg.bitcoind.sync_wait_minutes,
                blocks,
                headers,
                ibd
            );
        }
        tracing::info!(
            phase = "P1",
            check = 6,
            blocks,
            headers,
            initialblockdownload = ibd,
            "node is not synced yet, checking again in 60 s"
        );
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        waited_secs += 60;
    }
}

/// Resolve a path as far as the filesystem allows, so that comparisons are not
/// defeated by symlinks or `..` components.
fn resolved(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Files in `dir` that count as leftovers of an earlier run.
fn find_leftovers(dir: &Path, keep: &[PathBuf]) -> AppResult<(Vec<PathBuf>, u64)> {
    if !dir.exists() {
        // Check 9 reports the missing folder with a clearer message.
        return Ok((Vec::new(), 0));
    }
    let keep: Vec<PathBuf> = keep.iter().map(|k| resolved(k)).collect();
    let mut out = Vec::new();
    let mut bytes = 0u64;
    let entries = std::fs::read_dir(dir).map_err(|e| {
        err!(
            code::DUMP_DIR,
            Phase::P1,
            "cannot list dump folder {}: {}",
            dir.display(),
            e
        )
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| {
            err!(
                code::DUMP_DIR,
                Phase::P1,
                "cannot list dump folder {}: {}",
                dir.display(),
                e
            )
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_leftover_name(name) {
            continue;
        }
        let path = entry.path();
        if keep.contains(&resolved(&path)) {
            continue;
        }
        bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
        out.push(path);
    }
    out.sort();
    Ok((out, bytes))
}

/// `utxo-*.dat`, `utxo-*.dat.incomplete` and `utxo-*.json` (plus the sidecar's
/// own `.json.tmp`, which only this program writes).
pub fn is_leftover_name(name: &str) -> bool {
    name.starts_with("utxo-")
        && (name.ends_with(".dat")
            || name.ends_with(".dat.incomplete")
            || name.ends_with(".json")
            || name.ends_with(".json.tmp"))
}

/// Check 9: the folder exists and a file can be created, written, fsynced and
/// deleted in it.
fn check_dump_dir(dir: &Path, read_only: bool) -> AppResult<()> {
    if !dir.exists() {
        bail_app!(
            code::DUMP_DIR,
            Phase::P1,
            "dump folder {} does not exist",
            dir.display()
        );
    }
    if !dir.is_dir() {
        bail_app!(
            code::DUMP_DIR,
            Phase::P1,
            "dump folder {} is not a directory",
            dir.display()
        );
    }
    if read_only {
        // Do not write anything: ask the kernel instead.
        use nix::unistd::{access, AccessFlags};
        access(dir, AccessFlags::W_OK | AccessFlags::X_OK).map_err(|e| {
            err!(
                code::DUMP_DIR,
                Phase::P1,
                "dump folder {} is not writable: {}",
                dir.display(),
                e
            )
        })?;
        return Ok(());
    }
    let probe = dir.join(".utxoset-snapshot.probe");
    let io_err = |what: &str, e: std::io::Error| -> AppError {
        err!(
            code::DUMP_DIR,
            Phase::P1,
            "cannot {} test file {}: {}",
            what,
            probe.display(),
            e
        )
    };
    {
        let mut f = std::fs::File::create(&probe).map_err(|e| io_err("create", e))?;
        f.write_all(b"utxoset-snapshot probe\n")
            .map_err(|e| io_err("write", e))?;
        f.sync_all().map_err(|e| io_err("fsync", e))?;
    }
    std::fs::remove_file(&probe).map_err(|e| io_err("delete", e))?;
    Ok(())
}

/// Map an RPC failure onto an exit code, preferring 21 for auth problems.
pub fn rpc_error(default_code: i32, e: rpc::RpcError) -> AppError {
    let code = if e.is_auth() {
        code::BITCOIND
    } else {
        default_code
    };
    AppError::new(code, Phase::P1, e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftover_name_matching() {
        for name in [
            "utxo-20261213T030000Z.dat",
            "utxo-20261213T030000Z.dat.incomplete",
            "utxo-20261213T030000Z.json",
            "utxo-20261213T030000Z.json.tmp",
        ] {
            assert!(is_leftover_name(name), "{} should match", name);
        }
        for name in [
            ".utxoset-snapshot.lock",
            "debug.log",
            "something-utxo-x.dat",
            "utxo.dat",
            "utxo-x.txt",
            "utxo-x.dat.gz",
        ] {
            assert!(!is_leftover_name(name), "{} should not match", name);
        }
    }

    #[test]
    fn leftovers_are_found_and_kept_files_skipped() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "utxo-20260101T000000Z.dat",
            "utxo-20260101T000000Z.json",
            "utxo-20260102T000000Z.dat.incomplete",
            "unrelated.txt",
        ] {
            std::fs::write(dir.path().join(name), b"0123456789").unwrap();
        }
        let (found, bytes) = find_leftovers(dir.path(), &[]).unwrap();
        assert_eq!(found.len(), 3);
        assert_eq!(bytes, 30);

        let keep = vec![
            dir.path().join("utxo-20260101T000000Z.dat"),
            dir.path().join("utxo-20260101T000000Z.json"),
        ];
        let (found, bytes) = find_leftovers(dir.path(), &keep).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(bytes, 10);
        assert!(found[0].ends_with("utxo-20260102T000000Z.dat.incomplete"));
    }

    #[test]
    fn leftovers_on_a_missing_directory_are_empty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let (found, bytes) = find_leftovers(&missing, &[]).unwrap();
        assert!(found.is_empty());
        assert_eq!(bytes, 0);
    }

    #[test]
    fn dump_dir_probe_creates_and_removes_a_file() {
        let dir = tempfile::tempdir().unwrap();
        check_dump_dir(dir.path(), false).unwrap();
        assert!(
            std::fs::read_dir(dir.path()).unwrap().next().is_none(),
            "the probe file must be deleted again"
        );
        check_dump_dir(dir.path(), true).unwrap();
    }

    #[test]
    fn dump_dir_errors_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let e = check_dump_dir(&missing, false).unwrap_err();
        assert_eq!(e.code, code::DUMP_DIR);
        assert!(e.message.contains("does not exist"), "{}", e);

        let file = dir.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let e = check_dump_dir(&file, false).unwrap_err();
        assert_eq!(e.code, code::DUMP_DIR);
        assert!(e.message.contains("not a directory"), "{}", e);
    }

    #[test]
    fn load_options_keep_the_given_dump_and_sidecar() {
        let opts = Options::for_load(Path::new("/d/utxo-20261213T030000Z.dat"));
        assert!(!opts.need_dump_space);
        assert_eq!(opts.keep_files.len(), 2);
        assert!(opts.keep_files[0].ends_with("utxo-20261213T030000Z.dat"));
        assert!(opts.keep_files[1].ends_with("utxo-20261213T030000Z.json"));
    }

    #[test]
    fn auth_failures_always_map_to_exit_21() {
        let e = rpc_error(
            code::DUMP_FAILED,
            rpc::RpcError::Auth {
                method: "getnetworkinfo".to_string(),
            },
        );
        assert_eq!(e.code, code::BITCOIND);
        let e = rpc_error(
            code::DUMP_FAILED,
            rpc::RpcError::Rpc {
                method: "dumptxoutset".to_string(),
                code: -8,
                message: "boom".to_string(),
            },
        );
        assert_eq!(e.code, code::DUMP_FAILED);
    }
}
