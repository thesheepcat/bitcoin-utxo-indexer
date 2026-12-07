//! utxoset-snapshot: a weekly snapshot of the Bitcoin UTXO set from a pruned
//! Bitcoin Core node into PostgreSQL.
//!
//! See SPEC.md. Every phase, exit code and check is numbered after it.

mod config;
mod copy_binary;
mod db;
mod decoder;
mod exit;
mod lock;
mod logging;
mod phases;
mod rpc;
mod sidecar;
mod supply;
mod timer;
mod util;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use clap::{Parser, Subcommand};
use time::OffsetDateTime;

use crate::config::{Config, RpcAuth};
use crate::exit::{code, AppError, AppResult, Phase};
use crate::phases::{block_dates, cleanup, dump, finalize, load, precheck, swap, Timings};
use crate::rpc::RpcClient;
use crate::sidecar::{Sidecar, Stage};

/// Set once the tracing subscriber is installed, so early failures still reach
/// the operator on stderr.
static LOGGING_READY: AtomicBool = AtomicBool::new(false);

const DEFAULT_CONFIG: &str = "/etc/utxoset-snapshot/config.toml";

#[derive(Debug, Parser)]
#[command(
    name = "utxoset-snapshot",
    version,
    about = "Weekly snapshot of the Bitcoin UTXO set into PostgreSQL",
    long_about = None
)]
struct Cli {
    /// Path to the configuration file.
    #[arg(long, global = true, value_name = "path", default_value = DEFAULT_CONFIG)]
    config: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// The full job, P1-P8 (run by the timer).
    Run,
    /// P1 checks only, read-only: no waiting for sync, no deletions.
    Check,
    /// P3-P8 using an existing dump and its sidecar file.
    Load {
        /// The dump file written by an earlier run.
        #[arg(long, value_name = "dump.dat")]
        file: PathBuf,
    },
    /// P7-P8 for a staging table left behind by a swap that gave up.
    Swap,
    /// Print snapshot_info and the sizes of utxoset.utxos and its indexes.
    Status,
    /// Create the roles, schemas and snapshot_info table (once, at install).
    InitDb,
    /// Write the systemd timer from [schedule], reload systemd and enable it.
    InstallTimer,
}

impl Command {
    /// Which commands write a per-run log file (SPEC §12).
    fn writes_log_file(&self) -> bool {
        matches!(self, Command::Run | Command::Load { .. } | Command::Swap)
    }

    fn name(&self) -> &'static str {
        match self {
            Command::Run => "run",
            Command::Check => "check",
            Command::Load { .. } => "load",
            Command::Swap => "swap",
            Command::Status => "status",
            Command::InitDb => "init-db",
            Command::InstallTimer => "install-timer",
        }
    }
}

fn main() {
    let cli = Cli::parse();
    let started = util::now_utc();
    let exit_code = match dispatch(&cli, started) {
        Ok(()) => {
            if LOGGING_READY.load(Ordering::SeqCst) {
                tracing::info!(
                    phase = "start",
                    exit_code = code::OK,
                    command = cli.command.name(),
                    "utxoset-snapshot finished"
                );
            }
            code::OK
        }
        Err(e) => {
            report(&e);
            e.code
        }
    };
    std::process::exit(exit_code);
}

fn report(e: &AppError) {
    if LOGGING_READY.load(Ordering::SeqCst) {
        tracing::error!(
            phase = e.phase.as_str(),
            exit_code = e.code,
            error = %e.message,
            "utxoset-snapshot failed"
        );
    }
    eprintln!(
        "utxoset-snapshot: [{}] {} (exit {})",
        e.phase, e.message, e.code
    );
}

fn dispatch(cli: &Cli, started: OffsetDateTime) -> AppResult<()> {
    // P1 check 2: config valid.
    let cfg = Config::load(&cli.config)?;

    // P1 check 3: logging ready (file, plus retention, for run/load/swap).
    let log = logging::init(&cfg, cli.command.writes_log_file(), started)?;
    LOGGING_READY.store(true, Ordering::SeqCst);

    tracing::info!(
        phase = "start",
        version = env!("CARGO_PKG_VERSION"),
        command = cli.command.name(),
        config = %cli.config.display(),
        log_file = %log
            .file
            .as_deref()
            .map(Path::to_string_lossy)
            .unwrap_or(std::borrow::Cow::Borrowed("(stderr only)")),
        started = %util::fmt_rfc3339(started),
        "utxoset-snapshot starting"
    );
    log_config(&cfg);

    match &cli.command {
        // install-timer touches no network and no database.
        Command::InstallTimer => timer::install(&cfg),
        command => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| {
                    exit::AppError::new(
                        code::INTERNAL,
                        Phase::Start,
                        format!("cannot start the async runtime: {}", e),
                    )
                })?;
            rt.block_on(async_dispatch(&cfg, command, started))
        }
    }
}

/// Log the effective configuration.
///
/// Only the *locations* of the credentials are logged, never a cookie or a
/// password. `rpc_url` is safe to log because validation refuses a URL that
/// embeds credentials.
fn log_config(cfg: &Config) {
    tracing::info!(
        phase = "start",
        rpc_url = %cfg.bitcoind.rpc_url,
        auth = %cfg.bitcoind.auth,
        rpc_user = %cfg.bitcoind.rpc_user,
        rpc_password = ?cfg.bitcoind.rpc_password,
        cookie_file = %cfg.bitcoind.cookie_file.display(),
        rpc_timeout_s = cfg.bitcoind.rpc_timeout_s,
        network = %cfg.bitcoind.network,
        sync_wait_minutes = cfg.bitcoind.sync_wait_minutes,
        dump_dir = %cfg.dump.dir.display(),
        dump_min_free_gb = cfg.dump.min_free_gb,
        keep_on_failure = cfg.dump.keep_on_failure,
        db_host = %cfg.database.host,
        db_port = cfg.database.port,
        db_name = %cfg.database.dbname,
        db_user = %cfg.database.user,
        db_admin_user = %cfg.database.admin_user,
        db_data_fs_path = %cfg.database.data_fs_path.display(),
        db_min_free_gb = cfg.database.min_free_gb,
        swap_lock_timeout_s = cfg.database.swap_lock_timeout_s,
        swap_max_wait_minutes = cfg.database.swap_max_wait_minutes,
        decode_threads = cfg.decode_threads(),
        batch_size = cfg.load.batch_size,
        verify_sample = cfg.load.verify_sample,
        schedule_day = %cfg.schedule.day,
        schedule_time = %cfg.schedule.time,
        log_level = %cfg.logging.level,
        log_format = %cfg.logging.format,
        log_dir = %cfg.logging.dir.display(),
        keep_runs = cfg.logging.keep_runs,
        "configuration"
    );
}

async fn async_dispatch(cfg: &Config, command: &Command, started: OffsetDateTime) -> AppResult<()> {
    match command {
        Command::Run => cmd_run(cfg, started).await,
        Command::Check => cmd_check(cfg).await,
        Command::Load { file } => cmd_load(cfg, file).await,
        Command::Swap => cmd_swap(cfg).await,
        Command::Status => cmd_status(cfg).await,
        Command::InitDb => cmd_init_db(cfg).await,
        Command::InstallTimer => unreachable!("handled synchronously"),
    }
}

/// Build the RPC client from whichever credential source is configured.
///
/// The cookie is re-read at the start of every command, because bitcoind
/// regenerates it on each restart.
fn rpc_client(cfg: &Config, phase: Phase) -> AppResult<RpcClient> {
    let credentials = match cfg.rpc_auth() {
        RpcAuth::UserPass => {
            rpc::Credentials::new(&cfg.bitcoind.rpc_user, cfg.bitcoind.rpc_password.expose())
        }
        RpcAuth::Cookie => rpc::read_cookie(&cfg.bitcoind.cookie_file),
    }
    .map_err(|e| AppError::new(code::BITCOIND, phase, e.to_string()))?;
    tracing::debug!(
        phase = phase.as_str(),
        auth = cfg.rpc_auth().as_str(),
        rpc_user = credentials.user(),
        "RPC credentials loaded"
    );
    RpcClient::new(
        &cfg.bitcoind.rpc_url,
        credentials,
        cfg.bitcoind.rpc_timeout_s,
    )
    .map_err(|e| AppError::new(code::BITCOIND, phase, e.to_string()))
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

async fn cmd_run(cfg: &Config, _started: OffsetDateTime) -> AppResult<()> {
    let total_start = Instant::now();
    // P1 check 1: no other run.
    let lock = lock::acquire(&cfg.lock_path())?;
    tracing::info!(phase = "P1", check = 1, lock = %lock.path().display(), "lock taken");
    let client = rpc_client(cfg, Phase::P1)?;

    // P1 checks 4-11.
    let pre = precheck::run(cfg, &client, &precheck::Options::for_run()).await?;

    // P2.
    let mut timings = Timings::default();
    let p2 = Instant::now();
    let dumped = dump::run(cfg, &client, &pre.bitcoind_subversion).await?;
    timings.dump = Some(p2.elapsed());

    let dump_file = dumped.path.clone();
    let sidecar_file = dumped.sidecar_path.clone();

    let plan = Plan {
        dump_file: dump_file.clone(),
        sidecar_file: sidecar_file.clone(),
        coins_written: dumped.coins_written,
        base_height: dumped.base_height,
        base_hash: dumped.base_hash.clone(),
        snapshot_taken_at: util::fmt_rfc3339(dumped.snapshot_taken_at),
        bitcoind_version: pre.bitcoind_subversion.clone(),
    };

    match pipeline(cfg, &client, &plan, &mut timings, total_start).await {
        Ok(()) => Ok(()),
        Err(e) => {
            after_failure(cfg, &e, &dump_file, &sidecar_file).await;
            Err(e)
        }
    }
}

/// What P3-P8 need, whether it came from a fresh dump or from a sidecar.
struct Plan {
    dump_file: PathBuf,
    sidecar_file: PathBuf,
    coins_written: u64,
    base_height: u32,
    base_hash: String,
    snapshot_taken_at: String,
    bitcoind_version: String,
}

/// P3 to P8.
async fn pipeline(
    cfg: &Config,
    client: &RpcClient,
    plan: &Plan,
    timings: &mut Timings,
    total_start: Instant,
) -> AppResult<()> {
    // --- P3: block dates -------------------------------------------------
    let p3 = Instant::now();
    let (dates, block_time_unix) =
        block_dates::run(client, plan.base_height, &plan.base_hash).await?;
    timings.dates = Some(p3.elapsed());

    let block_time = util::from_unix_secs(i64::from(block_time_unix))
        .map(util::fmt_rfc3339)
        .ok_or_else(|| {
            AppError::new(
                code::CHAIN_CHANGED,
                Phase::P3,
                format!(
                    "block {} has an unusable header time {}",
                    plan.base_height, block_time_unix
                ),
            )
        })?;

    let mut sc = Sidecar::read(&plan.sidecar_file, Phase::P3)?;
    sc.block_time = Some(block_time.clone());
    sc.write(&plan.sidecar_file, Phase::P3)?;

    // --- P4 + P5: decode and load ---------------------------------------
    let p5 = Instant::now();
    let loaded = load::run(
        cfg,
        load::LoadInput {
            dump_path: &plan.dump_file,
            coins_written: plan.coins_written,
            base_height: plan.base_height,
            base_hash: &plan.base_hash,
            block_dates: dates,
        },
    )
    .await?;
    timings.load = Some(p5.elapsed());

    sc.loaded_rows = Some(loaded.loaded_rows);
    sc.total_sats = Some(loaded.total_sats);
    sc.stage = Stage::Loaded;
    sc.write(&plan.sidecar_file, Phase::P5)?;

    // --- P6: indexes and checks ------------------------------------------
    let p6 = Instant::now();
    let finalized = finalize::run(
        cfg,
        client,
        finalize::FinalizeInput {
            loaded_rows: loaded.loaded_rows,
            coins_written: plan.coins_written,
            total_sats: loaded.total_sats,
            base_height: plan.base_height,
            max_script_len: loaded.max_script_len,
        },
    )
    .await?;
    timings.indexes = Some(p6.elapsed());

    sc.stage = Stage::Verified;
    sc.write(&plan.sidecar_file, Phase::P6)?;

    // --- P7: swap ---------------------------------------------------------
    let info = snapshot_info(
        &plan.snapshot_taken_at,
        plan.base_height,
        &plan.base_hash,
        &block_time,
        loaded.loaded_rows,
        loaded.total_sats,
        &plan.bitcoind_version,
    )?;
    swap::run(cfg, &info).await?;

    // --- P8: clean-up ----------------------------------------------------
    let freed = cleanup::run(&plan.dump_file, &plan.sidecar_file);

    timings.total = total_start.elapsed();
    tracing::info!(
        phase = Phase::P8.as_str(),
        height = plan.base_height,
        utxos = loaded.loaded_rows,
        total_sats = loaded.total_sats,
        coins_read = loaded.coins_read,
        oversized_scripts = loaded.oversized_scripts,
        null_data_scripts = loaded.null_data_scripts,
        created_at_index_s = finalized.created_at_index.as_secs_f64(),
        script_pubkey_index_s = finalized.script_pubkey_index.as_secs_f64(),
        max_script_len = loaded.max_script_len,
        analyze_s = finalized.analyze.as_secs_f64(),
        checks_s = finalized.total.as_secs_f64(),
        sampled = finalized.verify.sampled,
        sample_found = finalized.verify.found,
        sample_spent = finalized.verify.spent,
        freed_bytes = freed,
        "{}",
        format!(
            "snapshot OK: height {}, {} UTXOs, {} BTC, {}",
            plan.base_height,
            util::fmt_thousands(loaded.loaded_rows),
            util::fmt_btc(loaded.total_sats),
            timings.summary()
        )
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn snapshot_info(
    snapshot_taken_at: &str,
    base_height: u32,
    base_hash: &str,
    block_time: &str,
    utxo_count: u64,
    total_sats: u64,
    bitcoind_version: &str,
) -> AppResult<swap::SnapshotInfo> {
    let block_height = i32::try_from(base_height).map_err(|_| {
        AppError::new(
            code::INTERNAL,
            Phase::P7,
            format!("base height {} does not fit in an integer", base_height),
        )
    })?;
    let utxo_count = i64::try_from(utxo_count).map_err(|_| {
        AppError::new(
            code::INTERNAL,
            Phase::P7,
            format!("utxo count {} does not fit in a bigint", utxo_count),
        )
    })?;
    let total_sats = i64::try_from(total_sats).map_err(|_| {
        AppError::new(
            code::INTERNAL,
            Phase::P7,
            format!("total_sats {} does not fit in a bigint", total_sats),
        )
    })?;
    let snapshot_taken_at = util::parse_rfc3339(snapshot_taken_at)
        .map(util::fmt_rfc3339)
        .ok_or_else(|| {
            AppError::new(
                code::INTERNAL,
                Phase::P7,
                format!(
                    "snapshot_taken_at {:?} is not a valid UTC timestamp",
                    snapshot_taken_at
                ),
            )
        })?;
    let block_time = util::parse_rfc3339(block_time)
        .map(util::fmt_rfc3339)
        .ok_or_else(|| {
            AppError::new(
                code::INTERNAL,
                Phase::P7,
                format!("block_time {:?} is not a valid UTC timestamp", block_time),
            )
        })?;
    Ok(swap::SnapshotInfo {
        snapshot_taken_at,
        block_height,
        block_hash: base_hash.to_ascii_lowercase(),
        block_time,
        utxo_count,
        total_sats,
        bitcoind_version: bitcoind_version.to_string(),
    })
}

/// Clean-up after a failure (SPEC §9 "Clean-up after a failure").
async fn after_failure(cfg: &Config, e: &AppError, dump_file: &Path, sidecar_file: &Path) {
    // P6 failures free the staging table's space.
    if e.phase == Phase::P6 {
        if let Err(drop_err) = load::drop_staging(cfg, Phase::P6).await {
            tracing::warn!(
                phase = "P6",
                error = %drop_err.message,
                "cannot drop the staging table after the failure"
            );
        }
    }
    // A swap that gave up keeps everything so that `swap` can finish later.
    if e.code == code::SWAP_GAVE_UP {
        tracing::info!(
            phase = "P7",
            dump = %dump_file.display(),
            sidecar = %sidecar_file.display(),
            "keeping the dump, sidecar and staging table for `utxoset-snapshot swap`"
        );
        return;
    }
    cleanup::discard_on_failure(dump_file, sidecar_file, cfg.dump.keep_on_failure);
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

async fn cmd_check(cfg: &Config) -> AppResult<()> {
    // P1 check 3, read-only: is the log directory usable?
    check_log_dir(cfg)?;
    let client = rpc_client(cfg, Phase::P1)?;
    let out = precheck::run(cfg, &client, &precheck::Options::for_check()).await?;

    println!(
        "bitcoind:        {} (version {})",
        out.bitcoind_subversion, out.bitcoind_version
    );
    println!("chain:           {}", out.chain);
    println!(
        "synced:          {} (blocks {}, headers {}, initialblockdownload {})",
        out.synced, out.blocks, out.headers, out.initial_block_download
    );
    println!(
        "postgresql:      server_version_num {}, initialised {}",
        out.schema.server_version_num,
        out.schema.initialised()
    );
    println!(
        "staging table:   {}",
        if out.staging_table_existed {
            "present (leftover)"
        } else {
            "absent"
        }
    );
    println!(
        "leftover files:  {} ({})",
        out.leftovers.len(),
        util::fmt_bytes(out.leftover_bytes)
    );
    for p in &out.leftovers {
        println!("                 {}", p.display());
    }
    println!(
        "free space:      dump {} on {}, database {} on {}{}",
        util::fmt_bytes(out.dump_dir_free_bytes),
        cfg.dump.dir.display(),
        util::fmt_bytes(out.db_fs_free_bytes),
        cfg.database.data_fs_path.display(),
        if out.same_filesystem {
            " (same filesystem)"
        } else {
            ""
        }
    );
    if !out.synced {
        println!("note:            the node is not synced; a scheduled run would wait up to {} minute(s) and then skip with exit 10", cfg.bitcoind.sync_wait_minutes);
    }
    Ok(())
}

fn check_log_dir(cfg: &Config) -> AppResult<()> {
    use nix::unistd::{access, AccessFlags};
    let dir = &cfg.logging.dir;
    if !dir.is_dir() {
        return Err(AppError::new(
            code::CONFIG,
            Phase::P1,
            format!("log directory {} does not exist", dir.display()),
        ));
    }
    access(dir.as_path(), AccessFlags::W_OK | AccessFlags::X_OK).map_err(|e| {
        AppError::new(
            code::CONFIG,
            Phase::P1,
            format!("log directory {} is not writable: {}", dir.display(), e),
        )
    })?;
    tracing::info!(
        phase = "P1",
        check = 3,
        dir = %dir.display(),
        "log directory is usable"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// load --file
// ---------------------------------------------------------------------------

async fn cmd_load(cfg: &Config, file: &Path) -> AppResult<()> {
    let total_start = Instant::now();
    let dump_file = std::fs::canonicalize(file).map_err(|e| {
        AppError::new(
            code::DUMP_DIR,
            Phase::P1,
            format!("cannot open dump file {}: {}", file.display(), e),
        )
    })?;
    let sidecar_file = sidecar::sidecar_path(&dump_file);
    let sc = Sidecar::read(&sidecar_file, Phase::P1)?;

    if sc.network != cfg.network().as_str() {
        return Err(AppError::new(
            code::WRONG_NETWORK,
            Phase::P1,
            format!(
                "the sidecar says network {:?} but the config says {:?}",
                sc.network,
                cfg.network().as_str()
            ),
        ));
    }

    let lock = lock::acquire(&cfg.lock_path())?;
    tracing::info!(phase = "P1", check = 1, lock = %lock.path().display(), "lock taken");
    let client = rpc_client(cfg, Phase::P1)?;
    let pre = precheck::run(cfg, &client, &precheck::Options::for_load(&dump_file)).await?;

    tracing::info!(
        phase = "P1",
        dump = %dump_file.display(),
        sidecar = %sidecar_file.display(),
        stage = sc.stage.as_str(),
        coins_written = sc.coins_written,
        base_height = sc.base_height,
        "loading an existing dump (P3-P8)"
    );

    // The sidecar's bitcoind version describes the node that wrote the dump;
    // use the running node's version only if the sidecar has none.
    let bitcoind_version = if sc.bitcoind_version.is_empty() {
        pre.bitcoind_subversion.clone()
    } else {
        sc.bitcoind_version.clone()
    };

    let plan = Plan {
        dump_file: dump_file.clone(),
        sidecar_file: sidecar_file.clone(),
        coins_written: sc.coins_written,
        base_height: sc.base_height,
        base_hash: sc.base_hash.clone(),
        snapshot_taken_at: sc.snapshot_taken_at.clone(),
        bitcoind_version,
    };

    let mut timings = Timings::default();
    match pipeline(cfg, &client, &plan, &mut timings, total_start).await {
        Ok(()) => Ok(()),
        Err(e) => {
            after_failure(cfg, &e, &dump_file, &sidecar_file).await;
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// swap
// ---------------------------------------------------------------------------

async fn cmd_swap(cfg: &Config) -> AppResult<()> {
    let lock = lock::acquire(&cfg.lock_path())?;
    tracing::info!(phase = "P7", lock = %lock.path().display(), "lock taken");

    // The database must be reachable and initialised, and the staging table
    // left by the earlier run must still be there.
    let handle = db::connect(cfg, &cfg.database.user, Phase::P7).await?;
    let state = db::schema_state(&handle, Phase::P7).await?;
    if !state.initialised() {
        return Err(AppError::new(
            code::DATABASE,
            Phase::P7,
            format!(
                "the database is not initialised (missing: {}) - run `utxoset-snapshot init-db`",
                state.missing().join(", ")
            ),
        ));
    }
    if !state.has_staging_table {
        return Err(AppError::new(
            code::DATABASE,
            Phase::P7,
            "utxoset_staging.utxos does not exist: there is nothing to swap in".to_string(),
        ));
    }
    drop(handle);

    let Some((sidecar_file, sc)) = sidecar::latest_verified(&cfg.dump.dir)? else {
        return Err(AppError::new(
            code::DUMP_DIR,
            Phase::P7,
            format!(
                "no sidecar with stage \"verified\" found in {}",
                cfg.dump.dir.display()
            ),
        ));
    };
    if sc.network != cfg.network().as_str() {
        return Err(AppError::new(
            code::WRONG_NETWORK,
            Phase::P7,
            format!(
                "the sidecar says network {:?} but the config says {:?}",
                sc.network,
                cfg.network().as_str()
            ),
        ));
    }

    tracing::info!(
        phase = "P7",
        sidecar = %sidecar_file.display(),
        base_height = sc.base_height,
        "finishing the swap for a verified staging table"
    );

    let info = snapshot_info(
        &sc.snapshot_taken_at,
        sc.base_height,
        &sc.base_hash,
        &sc.require_block_time(Phase::P7)?,
        sc.require_loaded_rows(Phase::P7)?,
        sc.require_total_sats(Phase::P7)?,
        &sc.bitcoind_version,
    )?;
    swap::run(cfg, &info).await?;
    cleanup::run(&sc.dump_file, &sidecar_file);
    tracing::info!(
        phase = "P8",
        "{}",
        format!(
            "swap OK: height {}, {} UTXOs, {} BTC",
            sc.base_height,
            util::fmt_thousands(info.utxo_count as u64),
            util::fmt_btc(info.total_sats as u64)
        )
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// status
// ---------------------------------------------------------------------------

async fn cmd_status(cfg: &Config) -> AppResult<()> {
    let handle = db::connect(cfg, &cfg.database.user, Phase::Start).await?;
    let rows = handle
        .client
        .query(db::sql::SNAPSHOT_INFO_SELECT, &[])
        .await
        .map_err(|e| {
            db::db_err(
                code::DATABASE,
                Phase::Start,
                "cannot read utxoset.snapshot_info",
                &e,
            )
        })?;
    match rows.first() {
        None => println!("snapshot_info:   (empty: no snapshot has been loaded yet)"),
        Some(r) => {
            let total_sats: i64 = r.get("total_sats");
            let utxo_count: i64 = r.get("utxo_count");
            println!(
                "snapshot_taken_at: {}",
                r.get::<_, String>("snapshot_taken_at")
            );
            println!("block_height:      {}", r.get::<_, i32>("block_height"));
            println!("block_hash:        {}", r.get::<_, String>("block_hash"));
            println!("block_time:        {}", r.get::<_, String>("block_time"));
            println!(
                "utxo_count:        {}",
                util::fmt_thousands(utxo_count.max(0) as u64)
            );
            println!(
                "total_sats:        {} ({} BTC)",
                total_sats,
                util::fmt_btc(total_sats.max(0) as u64)
            );
            println!(
                "load_finished_at:  {}",
                r.get::<_, String>("load_finished_at")
            );
            println!(
                "bitcoind_version:  {}",
                r.get::<_, String>("bitcoind_version")
            );
        }
    }

    match handle.client.query_one(db::sql::SIZES_SELECT, &[]).await {
        Ok(r) => {
            let table: i64 = r.get("table_bytes");
            let indexes: i64 = r.get("indexes_bytes");
            let total: i64 = r.get("total_bytes");
            println!();
            println!(
                "utxoset.utxos:     {} (table), {} (indexes), {} (total)",
                util::fmt_bytes(table.max(0) as u64),
                util::fmt_bytes(indexes.max(0) as u64),
                util::fmt_bytes(total.max(0) as u64)
            );
        }
        Err(e) => {
            println!();
            println!("utxoset.utxos:     not present ({})", e);
            return Ok(());
        }
    }

    let rows = handle
        .client
        .query(db::sql::INDEX_SIZES_SELECT, &[])
        .await
        .map_err(|e| {
            db::db_err(
                code::DATABASE,
                Phase::Start,
                "cannot read the index sizes",
                &e,
            )
        })?;
    for r in rows {
        let name: String = r.get("index_name");
        let bytes: i64 = r.get("bytes");
        println!("  {:<24} {}", name, util::fmt_bytes(bytes.max(0) as u64));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// init-db
// ---------------------------------------------------------------------------

async fn cmd_init_db(cfg: &Config) -> AppResult<()> {
    let lock = lock::acquire(&cfg.lock_path())?;
    tracing::info!(phase = "start", lock = %lock.path().display(), "lock taken");
    db::init::run(cfg).await?;
    println!("init-db: roles, schemas and snapshot_info are in place");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn subcommand_names_match_the_spec() {
        let cmd = Cli::command();
        let mut names: Vec<String> = cmd
            .get_subcommands()
            .map(|s| s.get_name().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "check".to_string(),
                "init-db".to_string(),
                "install-timer".to_string(),
                "load".to_string(),
                "run".to_string(),
                "status".to_string(),
                "swap".to_string(),
            ]
        );
    }

    #[test]
    fn config_option_defaults_to_etc() {
        let cli = Cli::try_parse_from(["utxoset-snapshot", "run"]).unwrap();
        assert_eq!(cli.config, PathBuf::from(DEFAULT_CONFIG));
        assert!(matches!(cli.command, Command::Run));
    }

    #[test]
    fn config_option_is_global() {
        for args in [
            vec!["utxoset-snapshot", "--config", "/tmp/c.toml", "run"],
            vec!["utxoset-snapshot", "run", "--config", "/tmp/c.toml"],
            vec!["utxoset-snapshot", "status", "--config", "/tmp/c.toml"],
            vec![
                "utxoset-snapshot",
                "install-timer",
                "--config",
                "/tmp/c.toml",
            ],
        ] {
            let cli =
                Cli::try_parse_from(args.clone()).unwrap_or_else(|e| panic!("{:?}: {}", args, e));
            assert_eq!(cli.config, PathBuf::from("/tmp/c.toml"), "{:?}", args);
        }
    }

    #[test]
    fn load_requires_a_file() {
        assert!(Cli::try_parse_from(["utxoset-snapshot", "load"]).is_err());
        let cli =
            Cli::try_parse_from(["utxoset-snapshot", "load", "--file", "/d/utxo-x.dat"]).unwrap();
        match cli.command {
            Command::Load { ref file } => assert_eq!(file, Path::new("/d/utxo-x.dat")),
            ref other => panic!("{:?}", other),
        }
    }

    #[test]
    fn only_run_load_and_swap_write_a_log_file() {
        assert!(Command::Run.writes_log_file());
        assert!(Command::Swap.writes_log_file());
        assert!(Command::Load {
            file: PathBuf::from("/x")
        }
        .writes_log_file());
        assert!(!Command::Check.writes_log_file());
        assert!(!Command::Status.writes_log_file());
        assert!(!Command::InitDb.writes_log_file());
        assert!(!Command::InstallTimer.writes_log_file());
    }

    #[test]
    fn snapshot_info_conversion() {
        let info = snapshot_info(
            "2026-12-13T03:00:00Z",
            980_123,
            "00000000000000000000A1B2C3D4E5F60718293A4B5C6D7E8F90A1B2C3D4E5F6",
            "2026-12-13T02:51:12Z",
            164_012_345,
            1_987_654_321_000_000,
            "/Satoshi:32.1.0/",
        )
        .unwrap();
        assert_eq!(info.block_height, 980_123);
        assert_eq!(
            info.block_hash,
            "00000000000000000000a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f6"
        );
        assert_eq!(info.utxo_count, 164_012_345);
        assert_eq!(info.total_sats, 1_987_654_321_000_000);

        // Out-of-range values are refused rather than silently truncated.
        assert!(snapshot_info(
            "2026-12-13T03:00:00Z",
            u32::MAX,
            "0",
            "2026-12-13T02:51:12Z",
            1,
            1,
            "v"
        )
        .is_err());
        assert!(snapshot_info(
            "2026-12-13T03:00:00Z",
            1,
            "0",
            "2026-12-13T02:51:12Z",
            u64::MAX,
            1,
            "v"
        )
        .is_err());
    }

    /// Guard against accidentally changing the one line an operator greps for.
    #[test]
    fn summary_line_text() {
        let timings = Timings {
            dump: Some(std::time::Duration::from_secs(14 * 60)),
            dates: Some(std::time::Duration::from_secs(3 * 60)),
            load: Some(std::time::Duration::from_secs(11 * 60)),
            indexes: Some(std::time::Duration::from_secs(12 * 60)),
            total: std::time::Duration::from_secs(41 * 60),
        };
        let line = format!(
            "snapshot OK: height {}, {} UTXOs, {} BTC, {}",
            980_123,
            util::fmt_thousands(164_012_345),
            util::fmt_btc(1_987_654_321_000_000),
            timings.summary()
        );
        assert_eq!(
            line,
            "snapshot OK: height 980123, 164,012,345 UTXOs, 19,876,543.21000000 BTC, \
             dump 14m, dates 3m, load 11m, indexes 12m, total 41m"
        );
    }

    #[test]
    fn thresholds_are_wired_up() {
        assert_eq!(phases::verify::MAX_LOGGED_MISMATCHES, 20);
        assert_eq!(precheck::MIN_BITCOIND_VERSION, 280_000);
    }

    #[test]
    fn snapshot_info_rejects_bad_timestamps() {
        assert!(snapshot_info("not-a-time", 1, "00", "2026-12-13T02:51:12Z", 1, 1, "v").is_err());
        assert!(snapshot_info("2026-12-13T03:00:00Z", 1, "00", "whenever", 1, 1, "v").is_err());
        // An offset form is normalised to UTC.
        let info = snapshot_info(
            "2026-12-13T05:00:00+02:00",
            1,
            "00",
            "2026-12-13T02:51:12Z",
            1,
            1,
            "v",
        )
        .unwrap();
        assert_eq!(info.snapshot_taken_at, "2026-12-13T03:00:00Z");
    }
}
