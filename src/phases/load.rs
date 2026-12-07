//! P4 + P5: decode the dump and load it with a binary `COPY`, as one
//! pipeline and one database transaction (SPEC §9 P4+P5).

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use crossbeam_channel::{Receiver, Sender};
use futures::SinkExt;

use crate::config::Config;
use crate::copy_binary::{self, Row};
use crate::db;
use crate::decoder::{self, Batch, BodyReader, DumpReader};
use crate::exit::{code, AppError, AppResult, Phase};
use crate::phases::block_dates::BlockDates;
use crate::util;
use crate::{bail_app, err};

/// Read buffer for the dump file (SPEC §9 P4: an 8 MiB `BufReader`).
const READ_BUFFER: usize = 8 * 1024 * 1024;

/// Encoded chunks handed to the writer are flushed at about this size
/// (SPEC §9 P4: "about 1-4 MiB").
const CHUNK_TARGET: usize = 2 * 1024 * 1024;

/// How many batches may sit in the reader -> workers queue.
const WORK_QUEUE: usize = 4;

/// Progress is logged every this many rows (SPEC §9 P4+P5).
const PROGRESS_EVERY: u64 = 10_000_000;

/// What P4+P5 produced.
#[derive(Debug, Clone, Copy)]
pub struct LoadOutcome {
    /// Rows reported by `COPY ... finish()`.
    pub loaded_rows: u64,
    /// Sum of all amounts, accumulated in the reader.
    pub total_sats: u64,
    pub coins_read: u64,
    pub oversized_scripts: u64,
    pub null_data_scripts: u64,
    /// The longest decompressed scriptPubKey in the dump, in bytes.
    pub max_script_len: u32,
}

/// Everything P4+P5 needs to know about the dump.
#[derive(Debug, Clone)]
pub struct LoadInput<'a> {
    pub dump_path: &'a Path,
    pub coins_written: u64,
    pub base_height: u32,
    pub base_hash: &'a str,
    pub block_dates: Arc<BlockDates>,
}

/// State shared between the reader thread, the workers and the writer task.
struct Shared {
    stop: AtomicBool,
    error: Mutex<Option<AppError>>,
    coins_read: AtomicU64,
    total_sats: AtomicU64,
    oversized: AtomicU64,
    null_data: AtomicU64,
    max_script_len: AtomicU64,
}

impl Shared {
    fn new() -> Shared {
        Shared {
            stop: AtomicBool::new(false),
            error: Mutex::new(None),
            coins_read: AtomicU64::new(0),
            total_sats: AtomicU64::new(0),
            oversized: AtomicU64::new(0),
            null_data: AtomicU64::new(0),
            max_script_len: AtomicU64::new(0),
        }
    }

    /// Record the first error and ask everyone to stop.
    fn fail(&self, e: AppError) {
        let mut slot = self.error.lock().expect("error mutex poisoned");
        if slot.is_none() {
            *slot = Some(e);
        }
        self.stop.store(true, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn take_error(&self) -> Option<AppError> {
        self.error.lock().expect("error mutex poisoned").take()
    }
}

/// An encoded piece of the binary COPY stream.
struct Chunk {
    bytes: Vec<u8>,
    rows: u64,
}

/// Run P4+P5.
pub async fn run(cfg: &Config, input: LoadInput<'_>) -> AppResult<LoadOutcome> {
    let network = cfg.network();
    let batch_size = cfg.load.batch_size;
    let threads = cfg.decode_threads();
    let started = Instant::now();

    // --- Open the dump and check its header (SPEC §10.1) -----------------
    let file = File::open(input.dump_path).map_err(|e| {
        err!(
            code::DECODE,
            Phase::P4,
            "cannot open dump file {}: {}",
            input.dump_path.display(),
            e
        )
    })?;
    let mut reader = DumpReader::new(BufReader::with_capacity(READ_BUFFER, file));
    let header = decoder::read_header(&mut reader, network, input.base_hash, input.coins_written)
        .map_err(|e| err!(code::DECODE, Phase::P4, "{}", e))?;
    tracing::info!(
        phase = "P4",
        version = header.version,
        network = network.as_str(),
        base_hash = %header.base_hash_display(),
        coins = header.coin_count,
        threads,
        batch_size,
        "dump header accepted; decoding and loading"
    );
    let body = BodyReader::new(reader, header.coin_count, input.base_height);

    // --- Database side: one connection, one transaction ------------------
    let mut handle = db::connect(cfg, &cfg.database.user, Phase::P5).await?;
    let tx = handle.client.transaction().await.map_err(|e| {
        db::db_err(
            code::LOAD,
            Phase::P5,
            "cannot begin the load transaction",
            &e,
        )
    })?;
    tx.batch_execute(db::sql::CREATE_STAGING)
        .await
        .map_err(|e| {
            db::db_err(
                code::LOAD,
                Phase::P5,
                "cannot create utxoset_staging.utxos",
                &e,
            )
        })?;
    let mut sink = Box::pin(tx.copy_in(db::sql::COPY_STAGING).await.map_err(|e| {
        db::db_err(
            code::LOAD,
            Phase::P5,
            "cannot start COPY into utxoset_staging.utxos",
            &e,
        )
    })?);

    // --- Threads ---------------------------------------------------------
    let shared = Arc::new(Shared::new());
    let (work_tx, work_rx) = crossbeam_channel::bounded::<Batch>(WORK_QUEUE);
    let (pool_tx, pool_rx) = crossbeam_channel::bounded::<Batch>(WORK_QUEUE + threads + 2);
    let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::channel::<Chunk>(threads * 2);

    let mut handles = Vec::with_capacity(threads + 1);
    {
        let shared = Arc::clone(&shared);
        handles.push(
            std::thread::Builder::new()
                .name("utxo-reader".to_string())
                .spawn(move || reader_thread(body, batch_size, shared, work_tx, pool_rx))
                .map_err(|e| {
                    err!(
                        code::INTERNAL,
                        Phase::P4,
                        "cannot start the reader thread: {}",
                        e
                    )
                })?,
        );
    }
    for i in 0..threads {
        let shared = Arc::clone(&shared);
        let dates = Arc::clone(&input.block_dates);
        let work_rx = work_rx.clone();
        let pool_tx = pool_tx.clone();
        let chunk_tx = chunk_tx.clone();
        handles.push(
            std::thread::Builder::new()
                .name(format!("utxo-decode-{}", i))
                .spawn(move || worker_thread(dates, shared, work_rx, pool_tx, chunk_tx))
                .map_err(|e| {
                    err!(
                        code::INTERNAL,
                        Phase::P4,
                        "cannot start decoder thread {}: {}",
                        i,
                        e
                    )
                })?,
        );
    }
    // Only the workers may keep the chunk channel open.
    drop(chunk_tx);
    drop(work_rx);
    drop(pool_tx);

    // --- Writer: forward the encoded chunks to the COPY sink -------------
    let mut write_result: AppResult<u64> = Ok(0);
    if let Err(e) = sink
        .send(Bytes::from(copy_binary::file_header().to_vec()))
        .await
    {
        write_result = Err(db::db_err(
            code::LOAD,
            Phase::P5,
            "cannot write the COPY header",
            &e,
        ));
        shared.stop.store(true, Ordering::SeqCst);
    }

    let mut forwarded: u64 = 0;
    if write_result.is_ok() {
        let mut next_mark = PROGRESS_EVERY;
        while let Some(chunk) = chunk_rx.recv().await {
            let rows = chunk.rows;
            if let Err(e) = sink.send(Bytes::from(chunk.bytes)).await {
                write_result = Err(db::db_err(
                    code::LOAD,
                    Phase::P5,
                    "COPY into utxoset_staging.utxos failed",
                    &e,
                ));
                shared.stop.store(true, Ordering::SeqCst);
                break;
            }
            forwarded += rows;
            while forwarded >= next_mark {
                log_progress(forwarded, input.coins_written, started);
                next_mark += PROGRESS_EVERY;
            }
        }
    }

    // Let the threads finish, whatever happened.
    drop(chunk_rx);
    let mut panicked = false;
    for h in handles {
        if h.join().is_err() {
            panicked = true;
        }
    }

    // A decode error wins over a write error: it explains the write error.
    if let Some(e) = shared.take_error() {
        return Err(e);
    }
    if panicked {
        bail_app!(
            code::INTERNAL,
            Phase::P4,
            "a decoder thread panicked; see the log above"
        );
    }
    write_result?;

    // --- Finish the COPY and commit --------------------------------------
    sink.send(Bytes::from(copy_binary::file_trailer().to_vec()))
        .await
        .map_err(|e| db::db_err(code::LOAD, Phase::P5, "cannot write the COPY trailer", &e))?;
    let loaded_rows = sink
        .as_mut()
        .finish()
        .await
        .map_err(|e| db::db_err(code::LOAD, Phase::P5, "COPY did not complete", &e))?;
    drop(sink);

    let coins_read = shared.coins_read.load(Ordering::SeqCst);
    let total_sats = shared.total_sats.load(Ordering::SeqCst);
    let oversized_scripts = shared.oversized.load(Ordering::SeqCst);
    let null_data_scripts = shared.null_data.load(Ordering::SeqCst);
    let max_script_len = shared.max_script_len.load(Ordering::SeqCst) as u32;

    if coins_read != input.coins_written {
        bail_app!(
            code::DECODE,
            Phase::P4,
            "read {} coins from the dump but dumptxoutset reported {}",
            coins_read,
            input.coins_written
        );
    }
    if forwarded != coins_read {
        bail_app!(
            code::INTERNAL,
            Phase::P5,
            "encoded {} rows but read {} coins",
            forwarded,
            coins_read
        );
    }
    if loaded_rows != input.coins_written {
        bail_app!(
            code::LOAD,
            Phase::P5,
            "COPY reported {} rows but dumptxoutset reported {} coins",
            loaded_rows,
            input.coins_written
        );
    }

    tx.commit().await.map_err(|e| {
        db::db_err(
            code::LOAD,
            Phase::P5,
            "cannot commit the load transaction",
            &e,
        )
    })?;
    drop(handle);

    if oversized_scripts > 0 {
        tracing::warn!(
            phase = "P4",
            count = oversized_scripts,
            "oversized scripts were replaced with a one-byte OP_RETURN, mirroring Bitcoin Core"
        );
    }
    if null_data_scripts > 0 {
        tracing::warn!(
            phase = "P4",
            count = null_data_scripts,
            "null-data (OP_RETURN) scripts found in the dump; stored as `nonstandard`"
        );
    }

    let elapsed = started.elapsed();
    let rate = if elapsed.as_secs_f64() > 0.0 {
        loaded_rows as f64 / elapsed.as_secs_f64()
    } else {
        0.0
    };
    tracing::info!(
        phase = "P5",
        loaded_rows,
        total_sats,
        total_btc = %util::fmt_btc(total_sats),
        max_script_len,
        rows_per_second = rate.round() as u64,
        took = %util::fmt_duration(elapsed),
        "staging table loaded and committed"
    );

    Ok(LoadOutcome {
        loaded_rows,
        total_sats,
        coins_read,
        oversized_scripts,
        null_data_scripts,
        max_script_len,
    })
}

fn log_progress(rows: u64, total: u64, started: Instant) {
    let secs = started.elapsed().as_secs_f64();
    let rate = if secs > 0.0 { rows as f64 / secs } else { 0.0 };
    let remaining = total.saturating_sub(rows);
    let eta = if rate > 0.0 {
        std::time::Duration::from_secs_f64(remaining as f64 / rate)
    } else {
        std::time::Duration::ZERO
    };
    tracing::info!(
        phase = "P5",
        rows,
        total,
        rows_per_second = rate.round() as u64,
        eta = %util::fmt_duration(eta),
        "loading"
    );
}

/// Decompress one coin's script and encode its binary COPY row into `out`.
///
/// Returns `true` when the script is a null-data (`OP_RETURN`) script, which
/// must never appear in a UTXO dump: such outputs are provably unspendable and
/// Core does not keep them. It is reported as a warning with a count.
///
/// This is the whole of P4 for a single coin; the worker threads call it in a
/// loop and nothing else touches the row encoding.
fn encode_coin(
    out: &mut Vec<u8>,
    script: &mut Vec<u8>,
    coin: &decoder::RawCoin,
    payload: &[u8],
    dates: &BlockDates,
) -> Result<bool, AppError> {
    decoder::decompress_coin_script(coin, payload, script)
        .map_err(|e| AppError::new(code::DECODE, Phase::P4, e.message().to_string()))?;
    let created_at = dates.get(coin.height).ok_or_else(|| {
        err!(
            code::DECODE,
            Phase::P4,
            "no block date for height {} (only {} were fetched)",
            coin.height,
            dates.len()
        )
    })?;
    let txid_display = decoder::reverse_hash(&coin.txid);
    copy_binary::write_row(
        out,
        &Row {
            value_sats: coin.value_sats,
            created_at_unix: created_at,
            height: coin.height,
            vout: coin.vout,
            coinbase: coin.coinbase,
            txid_display: &txid_display,
            script_pubkey: script,
        },
    );
    Ok(script.first() == Some(&decoder::script::OP_RETURN))
}

/// The reader thread: parse the dump body and hand out batches.
fn reader_thread(
    mut body: BodyReader<BufReader<File>>,
    batch_size: usize,
    shared: Arc<Shared>,
    work_tx: Sender<Batch>,
    pool_rx: Receiver<Batch>,
) {
    loop {
        if shared.stopped() {
            break;
        }
        let mut batch = match pool_rx.try_recv() {
            Ok(b) => b,
            Err(_) => Batch::with_capacity(batch_size),
        };
        match body.next_batch(&mut batch, batch_size) {
            Ok(true) => {
                publish(&shared, &body);
                if work_tx.send(batch).is_err() {
                    break;
                }
            }
            Ok(false) => {
                publish(&shared, &body);
                break;
            }
            Err(e) => {
                shared.fail(AppError::new(
                    code::DECODE,
                    Phase::P4,
                    e.message().to_string(),
                ));
                break;
            }
        }
    }
    publish(&shared, &body);
    drop(work_tx);
}

fn publish(shared: &Shared, body: &BodyReader<BufReader<File>>) {
    shared.coins_read.store(body.coins_read(), Ordering::SeqCst);
    shared.total_sats.store(body.total_sats(), Ordering::SeqCst);
    shared
        .oversized
        .store(body.oversized_scripts(), Ordering::SeqCst);
    shared
        .max_script_len
        .store(u64::from(body.max_script_len()), Ordering::SeqCst);
}

/// A decoder worker: decompress each coin's script and encode its row (SPEC §9 P4).
fn worker_thread(
    dates: Arc<BlockDates>,
    shared: Arc<Shared>,
    work_rx: Receiver<Batch>,
    pool_tx: Sender<Batch>,
    chunk_tx: tokio::sync::mpsc::Sender<Chunk>,
) {
    let mut out: Vec<u8> = Vec::with_capacity(CHUNK_TARGET + 64 * 1024);
    let mut rows: u64 = 0;
    let mut script: Vec<u8> = Vec::with_capacity(128);
    let mut null_data: u64 = 0;

    while let Ok(mut batch) = work_rx.recv() {
        if shared.stopped() {
            return;
        }
        for coin in &batch.coins {
            match encode_coin(&mut out, &mut script, coin, batch.payload(coin), &dates) {
                Ok(true) => null_data += 1,
                Ok(false) => {}
                Err(e) => {
                    shared.fail(e);
                    return;
                }
            }
            rows += 1;
            if out.len() >= CHUNK_TARGET && !flush(&chunk_tx, &mut out, &mut rows) {
                return;
            }
        }
        batch.clear();
        let _ = pool_tx.try_send(batch);
    }

    if rows > 0 && !flush(&chunk_tx, &mut out, &mut rows) {
        return;
    }
    if null_data > 0 {
        shared.null_data.fetch_add(null_data, Ordering::SeqCst);
    }
}

/// Hand the encoded buffer to the writer. Returns `false` when the writer is
/// gone, which means the pipeline is shutting down.
fn flush(chunk_tx: &tokio::sync::mpsc::Sender<Chunk>, out: &mut Vec<u8>, rows: &mut u64) -> bool {
    let bytes = std::mem::replace(out, Vec::with_capacity(CHUNK_TARGET + 64 * 1024));
    let n = std::mem::replace(rows, 0);
    chunk_tx.blocking_send(Chunk { bytes, rows: n }).is_ok()
}

/// Drop the staging table, used when a later phase gives up (SPEC §9 P6).
pub async fn drop_staging(cfg: &Config, phase: Phase) -> AppResult<()> {
    let handle = db::connect(cfg, &cfg.database.user, phase).await?;
    handle
        .client
        .batch_execute(db::sql::DROP_STAGING)
        .await
        .map_err(|e| {
            db::db_err(
                code::DATABASE,
                phase,
                "cannot drop utxoset_staging.utxos",
                &e,
            )
        })?;
    tracing::info!(
        phase = phase.as_str(),
        "dropped utxoset_staging.utxos to free the space"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Network;
    use crate::decoder::amount::compress_amount;
    use crate::decoder::{Batch, BodyReader, DumpReader};
    use std::io::Cursor;

    // ---- a synthetic dump, decoded exactly as P4 would ------------------

    fn write_varint(mut n: u64) -> Vec<u8> {
        let mut tmp = [0u8; 10];
        let mut len = 0usize;
        loop {
            tmp[len] = (n & 0x7f) as u8 | if len != 0 { 0x80 } else { 0x00 };
            if n <= 0x7f {
                break;
            }
            n = (n >> 7) - 1;
            len += 1;
        }
        let mut out = Vec::new();
        loop {
            out.push(tmp[len]);
            if len == 0 {
                break;
            }
            len -= 1;
        }
        out
    }

    fn write_compact_size(n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        if n < 253 {
            out.push(n as u8);
        } else {
            out.push(0xfd);
            out.extend_from_slice(&(n as u16).to_le_bytes());
        }
        out
    }

    /// One coin as it appears in the dump body.
    struct Coin {
        vout: u64,
        height: u32,
        coinbase: bool,
        sats: u64,
        n_size: u32,
        payload: Vec<u8>,
    }

    fn coin_bytes(c: &Coin) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend(write_compact_size(c.vout));
        v.extend(write_varint(
            u64::from(c.height) * 2 + u64::from(c.coinbase),
        ));
        v.extend(write_varint(compress_amount(c.sats)));
        v.extend(write_varint(u64::from(c.n_size)));
        v.extend_from_slice(&c.payload);
        v
    }

    /// A raw (n_size >= 6) script.
    fn raw(script: &[u8]) -> (u32, Vec<u8>) {
        (script.len() as u32 + 6, script.to_vec())
    }

    // ---- a minimal binary COPY parser, for the assertions ---------------

    #[derive(Debug, PartialEq)]
    struct ParsedRow {
        value_sats: i64,
        created_at_micros: i64,
        height: i32,
        vout: i32,
        coinbase: bool,
        txid: Vec<u8>,
        script_pubkey: Vec<u8>,
    }

    fn parse_copy(bytes: &[u8]) -> Vec<ParsedRow> {
        let mut at = 0usize;
        assert_eq!(&bytes[..11], &copy_binary::SIGNATURE, "bad signature");
        at += 11;
        assert_eq!(&bytes[at..at + 4], &[0, 0, 0, 0], "flags must be zero");
        at += 4;
        assert_eq!(&bytes[at..at + 4], &[0, 0, 0, 0], "no header extension");
        at += 4;

        let mut rows = Vec::new();
        loop {
            let fields = i16::from_be_bytes([bytes[at], bytes[at + 1]]);
            at += 2;
            if fields == -1 {
                assert_eq!(at, bytes.len(), "trailing bytes after the COPY trailer");
                break;
            }
            assert_eq!(fields, 7, "every row has 7 fields");
            let take = |at: &mut usize| -> Vec<u8> {
                let len = i32::from_be_bytes([
                    bytes[*at],
                    bytes[*at + 1],
                    bytes[*at + 2],
                    bytes[*at + 3],
                ]);
                *at += 4;
                assert!(len >= 0, "no column is nullable any more");
                let n = len as usize;
                let v = bytes[*at..*at + n].to_vec();
                *at += n;
                v
            };
            let value_sats = i64::from_be_bytes(take(&mut at).try_into().unwrap());
            let created_at_micros = i64::from_be_bytes(take(&mut at).try_into().unwrap());
            let height = i32::from_be_bytes(take(&mut at).try_into().unwrap());
            let vout = i32::from_be_bytes(take(&mut at).try_into().unwrap());
            let cb = take(&mut at);
            assert_eq!(cb.len(), 1);
            let coinbase = cb[0] == 1;
            let txid = take(&mut at);
            let script_pubkey = take(&mut at);
            rows.push(ParsedRow {
                value_sats,
                created_at_micros,
                height,
                vout,
                coinbase,
                txid,
                script_pubkey,
            });
        }
        rows
    }

    #[test]
    fn whole_decode_and_encode_chain_over_a_synthetic_dump() {
        let network = Network::Regtest;
        let base_height: u32 = 5;
        // Header times for heights 0..=5.
        let times: Vec<u32> = vec![
            1_700_000_000,
            1_700_000_600,
            1_700_001_200,
            1_700_001_800,
            1_700_002_400,
            1_700_003_000,
        ];
        let dates = BlockDates::from_times(times.clone());

        let h20 = [0x11u8; 20];
        let h32 = [0x22u8; 32];
        let cpk: Vec<u8> =
            hex::decode("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
                .unwrap();

        // Two transactions: the first with three coins, the second with two.
        let txid_a = [0xaau8; 32];
        let txid_b = [0xbbu8; 32];

        let mut p2wpkh = vec![0x00u8, 0x14];
        p2wpkh.extend_from_slice(&h20);
        let mut p2tr = vec![0x51u8, 0x20];
        p2tr.extend_from_slice(&h32);
        let mut multisig = vec![0x51u8, 0x21];
        multisig.extend_from_slice(&cpk);
        multisig.extend_from_slice(&[0x51, 0xae]);

        let group_a: Vec<Coin> = vec![
            // P2PKH, special form 0, coinbase at height 0
            Coin {
                vout: 0,
                height: 0,
                coinbase: true,
                sats: 5_000_000_000,
                n_size: 0,
                payload: h20.to_vec(),
            },
            // P2SH, special form 1
            Coin {
                vout: 1,
                height: 1,
                coinbase: false,
                sats: 1,
                n_size: 1,
                payload: h20.to_vec(),
            },
            // P2PK with a compressed key, special form 2
            Coin {
                vout: 7,
                height: 2,
                coinbase: false,
                sats: 1_000_000,
                n_size: 2,
                payload: cpk[1..].to_vec(),
            },
        ];
        let (ns, pl) = raw(&p2wpkh);
        let group_b: Vec<Coin> = vec![
            Coin {
                vout: 0,
                height: 3,
                coinbase: false,
                sats: 100_000_000,
                n_size: ns,
                payload: pl,
            },
            {
                let (ns, pl) = raw(&p2tr);
                Coin {
                    vout: 1,
                    height: 4,
                    coinbase: false,
                    sats: 777,
                    n_size: ns,
                    payload: pl,
                }
            },
            {
                let (ns, pl) = raw(&multisig);
                Coin {
                    vout: 2,
                    height: 5,
                    coinbase: false,
                    sats: 2_100_000,
                    n_size: ns,
                    payload: pl,
                }
            },
        ];
        let total: u64 = group_a.iter().chain(&group_b).map(|c| c.sats).sum();
        let coin_count = (group_a.len() + group_b.len()) as u64;

        // Build the file.
        let mut hash_le = [0u8; 32];
        for (i, b) in hash_le.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7);
        }
        let mut file = Vec::new();
        file.extend_from_slice(&decoder::DUMP_MAGIC);
        file.extend_from_slice(&decoder::DUMP_VERSION.to_le_bytes());
        file.extend_from_slice(&network.magic());
        file.extend_from_slice(&hash_le);
        file.extend_from_slice(&coin_count.to_le_bytes());
        for (txid, group) in [(txid_a, &group_a), (txid_b, &group_b)] {
            file.extend_from_slice(&txid);
            file.extend(write_compact_size(group.len() as u64));
            for c in group {
                file.extend(coin_bytes(c));
            }
        }

        let base_hash = hex::encode(decoder::reverse_hash(&hash_le));

        // Decode exactly as P4 does.
        let mut reader = DumpReader::new(Cursor::new(file));
        let header = decoder::read_header(&mut reader, network, &base_hash, coin_count).unwrap();
        assert_eq!(header.coin_count, coin_count);
        let mut body = BodyReader::new(reader, header.coin_count, base_height);

        let mut out = Vec::new();
        out.extend_from_slice(&copy_binary::file_header());
        let mut script = Vec::new();
        let mut batch = Batch::with_capacity(2);
        let mut null_data = 0u64;
        // A batch size of 2 forces several batches, as the pipeline does.
        while body.next_batch(&mut batch, 2).unwrap() {
            for coin in &batch.coins {
                if encode_coin(&mut out, &mut script, coin, batch.payload(coin), &dates).unwrap() {
                    null_data += 1;
                }
            }
        }
        out.extend_from_slice(&copy_binary::file_trailer());

        assert_eq!(null_data, 0);
        assert_eq!(body.coins_read(), coin_count);
        assert_eq!(body.total_sats(), total);
        assert_eq!(body.oversized_scripts(), 0);

        let rows = parse_copy(&out);
        assert_eq!(rows.len(), coin_count as usize);

        // Row 0: the coinbase P2PKH, rebuilt from special form 0.
        let r = &rows[0];
        assert_eq!(r.value_sats, 5_000_000_000);
        assert_eq!(r.height, 0);
        assert_eq!(r.vout, 0);
        assert!(r.coinbase);
        assert_eq!(r.txid, decoder::reverse_hash(&txid_a).to_vec());
        assert_eq!(
            hex::encode(&r.script_pubkey),
            format!("76a914{}88ac", hex::encode(h20))
        );

        // Row 1: P2SH, rebuilt from special form 1.
        assert_eq!(rows[1].value_sats, 1);
        assert_eq!(rows[1].height, 1);
        assert!(!rows[1].coinbase);
        assert_eq!(
            hex::encode(&rows[1].script_pubkey),
            format!("a914{}87", hex::encode(h20))
        );

        // Row 2: P2PK with a compressed key, rebuilt from special form 2.
        assert_eq!(rows[2].vout, 7);
        assert_eq!(
            hex::encode(&rows[2].script_pubkey),
            format!("21{}ac", hex::encode(&cpk))
        );

        // Rows 3-5: raw scripts, stored exactly as they appear in the dump.
        assert_eq!(rows[3].script_pubkey, p2wpkh);
        assert_eq!(rows[4].script_pubkey, p2tr);
        assert_eq!(rows[4].value_sats, 777);
        assert_eq!(rows[4].height, 4);
        assert_eq!(rows[5].script_pubkey, multisig);
        assert_eq!(rows[5].height, 5);

        // created_at always matches the header time of the row's height.
        for r in &rows {
            assert_eq!(
                r.created_at_micros,
                copy_binary::unix_secs_to_pg_micros(i64::from(times[r.height as usize])),
                "created_at for height {}",
                r.height
            );
        }
    }

    #[test]
    fn encode_coin_reports_op_return_and_rejects_unknown_heights() {
        let dates = BlockDates::from_times(vec![1_700_000_000]);
        let mut out = Vec::new();
        let mut script = Vec::new();

        // An OP_RETURN script is stored verbatim and flagged.
        let op_return = [0x6au8, 0x04, 1, 2, 3, 4];
        let coin = decoder::RawCoin {
            txid: [0x01; 32],
            value_sats: 0,
            vout: 0,
            height: 0,
            n_size: op_return.len() as u32 + 6,
            script_off: 0,
            script_len: op_return.len() as u32,
            coinbase: false,
            oversized: false,
        };
        assert!(encode_coin(&mut out, &mut script, &coin, &op_return, &dates).unwrap());
        let rows = {
            let mut full = copy_binary::file_header().to_vec();
            full.extend_from_slice(&out);
            full.extend_from_slice(&copy_binary::file_trailer());
            parse_copy(&full)
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].script_pubkey, op_return.to_vec());

        // A script that merely contains 0x6a is not flagged.
        let plain = [0x51u8, 0x6a];
        let coin_plain = decoder::RawCoin {
            n_size: plain.len() as u32 + 6,
            script_len: plain.len() as u32,
            ..coin
        };
        assert!(!encode_coin(&mut Vec::new(), &mut script, &coin_plain, &plain, &dates).unwrap());

        // A height with no fetched block date is an error, not a panic.
        let coin = decoder::RawCoin { height: 7, ..coin };
        let e = encode_coin(&mut Vec::new(), &mut script, &coin, &op_return, &dates).unwrap_err();
        assert_eq!(e.code, code::DECODE);
        assert!(e.message.contains("no block date for height 7"), "{}", e);
    }

    #[test]
    fn oversized_script_encodes_as_a_one_byte_op_return() {
        let dates = BlockDates::from_times(vec![1_700_000_000]);
        let mut out = Vec::new();
        let mut script = Vec::new();
        let coin = decoder::RawCoin {
            txid: [0x01; 32],
            value_sats: 1,
            vout: 0,
            height: 0,
            n_size: 20_000,
            script_off: 0,
            script_len: 0,
            coinbase: false,
            oversized: true,
        };
        // Core substitutes a one-byte OP_RETURN, so this is reported as such.
        assert!(encode_coin(&mut out, &mut script, &coin, &[], &dates).unwrap());
        assert_eq!(script, vec![0x6a]);
    }

    #[test]
    fn constants_match_the_spec() {
        assert_eq!(READ_BUFFER, 8 * 1024 * 1024);
        assert_eq!(PROGRESS_EVERY, 10_000_000);
        assert!((1024 * 1024..=4 * 1024 * 1024).contains(&CHUNK_TARGET));
        assert_eq!(WORK_QUEUE, 4);
    }

    #[test]
    fn shared_keeps_the_first_error_and_stops() {
        let s = Shared::new();
        assert!(!s.stopped());
        assert!(s.take_error().is_none());
        s.fail(AppError::new(code::DECODE, Phase::P4, "first"));
        s.fail(AppError::new(code::LOAD, Phase::P5, "second"));
        assert!(s.stopped());
        let e = s.take_error().unwrap();
        assert_eq!(e.code, code::DECODE);
        assert_eq!(e.message, "first");
        assert!(s.take_error().is_none());
    }
}
