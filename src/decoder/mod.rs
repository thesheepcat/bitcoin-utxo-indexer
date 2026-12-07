//! UTXO dump file decoder (SPEC §10).
//!
//! Ported from Bitcoin Core 32.1: `src/node/utxo_snapshot.h`
//! (`SnapshotMetadata::Serialize`), `src/rpc/blockchain.cpp`
//! (`WriteUTXOSnapshot`), `src/coins.h` (`Coin::Serialize`),
//! `src/compressor.h`, and `contrib/utxo-tools/utxo_to_sqlite.py`.

pub mod amount;
pub mod script;
pub mod varint;

use std::io::Read;

use self::script::ScriptForm;
use crate::config::Network;

/// An error while decoding the dump file. Maps to exit code 40.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct DecodeError(String);

impl DecodeError {
    pub fn new(message: impl Into<String>) -> Self {
        DecodeError(message.into())
    }
    pub fn message(&self) -> &str {
        &self.0
    }
}

/// `SNAPSHOT_MAGIC_BYTES`: `"utxo" || 0xff`.
pub const DUMP_MAGIC: [u8; 5] = [0x75, 0x74, 0x78, 0x6f, 0xff];

/// The only supported dump format version (`SnapshotMetadata::VERSION`).
pub const DUMP_VERSION: u16 = 2;

/// Header size in bytes: 5 + 2 + 4 + 32 + 8.
pub const HEADER_LEN: usize = 51;

/// `MAX_MONEY` from Core's `src/consensus/amount.h`, in satoshis.
pub const MAX_MONEY: u64 = 2_100_000_000_000_000;

/// A positioned reader over the dump file.
pub struct DumpReader<R: Read> {
    inner: R,
    pos: u64,
}

impl<R: Read> DumpReader<R> {
    pub fn new(inner: R) -> Self {
        DumpReader { inner, pos: 0 }
    }

    /// Byte offset of the next unread byte.
    pub fn pos(&self) -> u64 {
        self.pos
    }

    pub fn read_u8(&mut self) -> Result<u8, DecodeError> {
        let mut b = [0u8; 1];
        self.read_exact(&mut b)?;
        Ok(b[0])
    }

    pub fn read_array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let mut buf = [0u8; N];
        self.read_exact(&mut buf)?;
        Ok(buf)
    }

    pub fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), DecodeError> {
        match self.inner.read_exact(buf) {
            Ok(()) => {
                self.pos += buf.len() as u64;
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                Err(DecodeError::new(format!(
                    "unexpected end of dump file at offset {}: wanted {} more byte(s)",
                    self.pos,
                    buf.len()
                )))
            }
            Err(e) => Err(DecodeError::new(format!(
                "error reading dump file at offset {}: {}",
                self.pos, e
            ))),
        }
    }

    /// Read `n` bytes and append them to `out`.
    pub fn read_into(&mut self, n: usize, out: &mut Vec<u8>) -> Result<(), DecodeError> {
        let start = out.len();
        out.resize(start + n, 0);
        self.read_exact(&mut out[start..])
    }

    /// Read and discard `n` bytes (Core's `s.ignore(n)`).
    pub fn skip(&mut self, n: u64) -> Result<(), DecodeError> {
        let mut left = n;
        let mut buf = [0u8; 8192];
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            self.read_exact(&mut buf[..want])?;
            left -= want as u64;
        }
        Ok(())
    }

    /// `true` when the file ends exactly here. Consumes nothing on EOF.
    pub fn at_eof(&mut self) -> Result<bool, DecodeError> {
        let mut b = [0u8; 1];
        match self.inner.read(&mut b) {
            Ok(0) => Ok(true),
            Ok(n) => {
                self.pos += n as u64;
                Ok(false)
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => self.at_eof(),
            Err(e) => Err(DecodeError::new(format!(
                "error reading dump file at offset {}: {}",
                self.pos, e
            ))),
        }
    }
}

/// The dump file header (SPEC §10.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DumpHeader {
    pub version: u16,
    pub network_magic: [u8; 4],
    /// The base block hash in file (internal) byte order.
    pub base_block_hash_le: [u8; 32],
    pub coin_count: u64,
}

impl DumpHeader {
    /// The base block hash in explorer (display) byte order, lowercase hex.
    pub fn base_hash_display(&self) -> String {
        let mut h = self.base_block_hash_le;
        h.reverse();
        hex::encode(h)
    }
}

/// Reverse a 32-byte hash between file (internal) and display byte order.
pub fn reverse_hash(h: &[u8; 32]) -> [u8; 32] {
    let mut out = *h;
    out.reverse();
    out
}

/// Read and check the dump header (SPEC §10.1).
///
/// `expected_base_hash` is the `base_hash` reported by `dumptxoutset`, in
/// display byte order and lowercase hex. `expected_coins` is `coins_written`.
pub fn read_header<R: Read>(
    r: &mut DumpReader<R>,
    network: Network,
    expected_base_hash: &str,
    expected_coins: u64,
) -> Result<DumpHeader, DecodeError> {
    let magic = r.read_array::<5>()?;
    if magic != DUMP_MAGIC {
        return Err(DecodeError::new(format!(
            "not a UTXO dump: magic bytes are {} (expected {})",
            hex::encode(magic),
            hex::encode(DUMP_MAGIC)
        )));
    }
    let version = u16::from_le_bytes(r.read_array::<2>()?);
    if version != DUMP_VERSION {
        return Err(DecodeError::new(format!(
            "unsupported dump version {} (only version {} is supported)",
            version, DUMP_VERSION
        )));
    }
    let network_magic = r.read_array::<4>()?;
    if network_magic != network.magic() {
        return Err(DecodeError::new(format!(
            "dump is for a different network: magic {} (expected {} for {})",
            hex::encode(network_magic),
            hex::encode(network.magic()),
            network.as_str()
        )));
    }
    let base_block_hash_le = r.read_array::<32>()?;
    let coin_count = u64::from_le_bytes(r.read_array::<8>()?);

    let header = DumpHeader {
        version,
        network_magic,
        base_block_hash_le,
        coin_count,
    };

    let got = header.base_hash_display();
    if !got.eq_ignore_ascii_case(expected_base_hash) {
        return Err(DecodeError::new(format!(
            "dump base block hash {} does not match the expected {}",
            got, expected_base_hash
        )));
    }
    if coin_count != expected_coins {
        return Err(DecodeError::new(format!(
            "dump header says {} coins, but dumptxoutset reported {}",
            coin_count, expected_coins
        )));
    }
    debug_assert_eq!(r.pos(), HEADER_LEN as u64);
    Ok(header)
}

/// One coin as stored in the dump, with its compressed script kept in the
/// batch's arena so that decoding costs no per-coin allocation.
#[derive(Debug, Clone, Copy)]
pub struct RawCoin {
    /// The transaction id in file (internal) byte order.
    pub txid: [u8; 32],
    pub value_sats: u64,
    pub vout: u32,
    pub height: u32,
    /// The compressed script's size field, as read from the file.
    pub n_size: u32,
    /// Offset of the compressed payload inside the batch arena.
    pub script_off: u32,
    /// Length of the compressed payload inside the batch arena.
    pub script_len: u32,
    pub coinbase: bool,
    /// `true` when Core would substitute a one-byte `OP_RETURN` script
    /// because the stored script was longer than `MAX_SCRIPT_SIZE`.
    pub oversized: bool,
}

/// A batch of coins handed from the reader thread to a worker thread.
#[derive(Debug, Default)]
pub struct Batch {
    pub coins: Vec<RawCoin>,
    /// Compressed script payloads, concatenated.
    pub arena: Vec<u8>,
}

impl Batch {
    pub fn with_capacity(n: usize) -> Self {
        Batch {
            coins: Vec::with_capacity(n),
            // Most scripts compress to 20-34 bytes.
            arena: Vec::with_capacity(n * 36),
        }
    }

    pub fn clear(&mut self) {
        self.coins.clear();
        self.arena.clear();
    }

    /// The compressed payload of a coin in this batch.
    pub fn payload(&self, coin: &RawCoin) -> &[u8] {
        let off = coin.script_off as usize;
        &self.arena[off..off + coin.script_len as usize]
    }
}

/// Sequential reader over the dump body (SPEC §10.2), with the checks from
/// SPEC §9 "Checks while decoding".
pub struct BodyReader<R: Read> {
    r: DumpReader<R>,
    coin_count: u64,
    base_height: u32,
    coins_read: u64,
    total_sats: u64,
    prevout_hash: [u8; 32],
    coins_per_hash_left: u64,
    oversized_scripts: u64,
    max_script_len: u32,
    finished: bool,
}

impl<R: Read> BodyReader<R> {
    pub fn new(r: DumpReader<R>, coin_count: u64, base_height: u32) -> Self {
        BodyReader {
            r,
            coin_count,
            base_height,
            coins_read: 0,
            total_sats: 0,
            prevout_hash: [0u8; 32],
            coins_per_hash_left: 0,
            oversized_scripts: 0,
            max_script_len: 0,
            finished: false,
        }
    }

    pub fn coins_read(&self) -> u64 {
        self.coins_read
    }

    pub fn total_sats(&self) -> u64 {
        self.total_sats
    }

    pub fn oversized_scripts(&self) -> u64 {
        self.oversized_scripts
    }

    /// The longest decompressed scriptPubKey seen so far, in bytes. P6 uses it
    /// to warn before building the `script_pubkey` index.
    pub fn max_script_len(&self) -> u32 {
        self.max_script_len
    }

    /// Fill `batch` with up to `batch_size` coins.
    ///
    /// Returns `false` once every coin has been read; at that point the file
    /// must end exactly, otherwise this fails.
    pub fn next_batch(
        &mut self,
        batch: &mut Batch,
        batch_size: usize,
    ) -> Result<bool, DecodeError> {
        batch.clear();
        if self.finished {
            return Ok(false);
        }
        while batch.coins.len() < batch_size && self.coins_read < self.coin_count {
            self.read_coin(batch)?;
        }
        if self.coins_read == self.coin_count {
            self.finish()?;
        }
        Ok(!batch.coins.is_empty())
    }

    fn finish(&mut self) -> Result<(), DecodeError> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if self.coins_per_hash_left != 0 {
            return Err(DecodeError::new(format!(
                "dump ended with {} coin(s) still announced for the last transaction",
                self.coins_per_hash_left
            )));
        }
        if !self.r.at_eof()? {
            return Err(DecodeError::new(format!(
                "dump file has trailing bytes after the last coin (offset {})",
                self.r.pos() - 1
            )));
        }
        Ok(())
    }

    fn read_coin(&mut self, batch: &mut Batch) -> Result<(), DecodeError> {
        // Coins are grouped by transaction id.
        if self.coins_per_hash_left == 0 {
            self.prevout_hash = self.r.read_array::<32>()?;
            self.coins_per_hash_left = varint::read_compact_size(&mut self.r)?;
            if self.coins_per_hash_left == 0 {
                return Err(DecodeError::new(format!(
                    "transaction {} announces 0 coins at offset {}",
                    hex::encode(reverse_hash(&self.prevout_hash)),
                    self.r.pos()
                )));
            }
            if self.coins_per_hash_left > self.coin_count - self.coins_read {
                return Err(DecodeError::new(format!(
                    "transaction {} announces {} coins but only {} are left in the dump",
                    hex::encode(reverse_hash(&self.prevout_hash)),
                    self.coins_per_hash_left,
                    self.coin_count - self.coins_read
                )));
            }
        }

        let vout_at = self.r.pos();
        let vout = varint::read_compact_size(&mut self.r)?;
        if vout > u64::from(i32::MAX as u32) {
            return Err(DecodeError::new(format!(
                "output index {} at offset {} does not fit in a PostgreSQL integer",
                vout, vout_at
            )));
        }

        let code = varint::read_varint_u32(&mut self.r)?;
        let height = code >> 1;
        let coinbase = code & 1 == 1;
        if height > self.base_height {
            return Err(DecodeError::new(format!(
                "coin at offset {} has height {}, above the dump's base height {}",
                vout_at, height, self.base_height
            )));
        }

        let amount_at = self.r.pos();
        let value_sats = amount::decompress_amount(varint::read_varint_u64(&mut self.r)?);
        if value_sats > MAX_MONEY {
            return Err(DecodeError::new(format!(
                "coin at offset {} has amount {} satoshis, above MAX_MONEY ({})",
                amount_at, value_sats, MAX_MONEY
            )));
        }
        self.total_sats = self.total_sats.checked_add(value_sats).ok_or_else(|| {
            DecodeError::new(format!(
                "total amount overflows after the coin at offset {}",
                amount_at
            ))
        })?;

        let n_size = varint::read_varint_u32(&mut self.r)?;
        let form = script::script_form(n_size);
        self.max_script_len = self
            .max_script_len
            .max(script::decompressed_len(form) as u32);
        let script_off = batch.arena.len();
        let mut oversized = false;
        let script_len = match form {
            ScriptForm::Special { payload_len, .. } => {
                self.r.read_into(payload_len, &mut batch.arena)?;
                payload_len
            }
            ScriptForm::Raw { len } => {
                self.r.read_into(len, &mut batch.arena)?;
                len
            }
            ScriptForm::Oversized { skip } => {
                // Mirror Core: read the bytes, ignore them, substitute OP_RETURN.
                self.r.skip(skip)?;
                self.oversized_scripts += 1;
                oversized = true;
                0
            }
        };

        batch.coins.push(RawCoin {
            txid: self.prevout_hash,
            value_sats,
            vout: vout as u32,
            height,
            n_size,
            script_off: script_off as u32,
            script_len: script_len as u32,
            coinbase,
            oversized,
        });
        self.coins_per_hash_left -= 1;
        self.coins_read += 1;
        Ok(())
    }
}

/// Decompress a coin's script into `out` (SPEC §10.4).
pub fn decompress_coin_script(
    coin: &RawCoin,
    payload: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    if coin.oversized {
        out.clear();
        out.push(script::OP_RETURN);
        return Ok(());
    }
    if coin.n_size < script::N_SPECIAL_SCRIPTS {
        script::decompress_special(coin.n_size, payload, out)
    } else {
        out.clear();
        out.extend_from_slice(payload);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn write_varint(mut n: u64) -> Vec<u8> {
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

    pub fn write_compact_size(n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        if n < 253 {
            out.push(n as u8);
        } else if n <= u64::from(u16::MAX) {
            out.push(0xfd);
            out.extend_from_slice(&(n as u16).to_le_bytes());
        } else if n <= u64::from(u32::MAX) {
            out.push(0xfe);
            out.extend_from_slice(&(n as u32).to_le_bytes());
        } else {
            out.push(0xff);
            out.extend_from_slice(&n.to_le_bytes());
        }
        out
    }

    pub fn header_bytes(magic: [u8; 4], version: u16, hash_le: [u8; 32], coins: u64) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&DUMP_MAGIC);
        v.extend_from_slice(&version.to_le_bytes());
        v.extend_from_slice(&magic);
        v.extend_from_slice(&hash_le);
        v.extend_from_slice(&coins.to_le_bytes());
        v
    }

    fn hash_le() -> [u8; 32] {
        let mut h = [0u8; 32];
        for (i, b) in h.iter_mut().enumerate() {
            *b = i as u8;
        }
        h
    }

    fn display_hash() -> String {
        hex::encode(reverse_hash(&hash_le()))
    }

    fn rdr(bytes: &[u8]) -> DumpReader<std::io::Cursor<Vec<u8>>> {
        DumpReader::new(std::io::Cursor::new(bytes.to_vec()))
    }

    #[test]
    fn header_is_51_bytes_and_parses() {
        let bytes = header_bytes(Network::Main.magic(), 2, hash_le(), 1234);
        assert_eq!(bytes.len(), HEADER_LEN);
        let mut r = rdr(&bytes);
        let h = read_header(&mut r, Network::Main, &display_hash(), 1234).unwrap();
        assert_eq!(h.version, 2);
        assert_eq!(h.coin_count, 1234);
        assert_eq!(h.base_hash_display(), display_hash());
        assert_eq!(r.pos(), 51);
    }

    #[test]
    fn header_rejects_wrong_magic() {
        let mut bytes = header_bytes(Network::Main.magic(), 2, hash_le(), 1);
        bytes[0] = 0x00;
        let e = read_header(&mut rdr(&bytes), Network::Main, &display_hash(), 1).unwrap_err();
        assert!(e.message().contains("not a UTXO dump"), "{}", e);
    }

    #[test]
    fn header_rejects_unknown_version() {
        for v in [0u16, 1, 3, 65535] {
            let bytes = header_bytes(Network::Main.magic(), v, hash_le(), 1);
            let e = read_header(&mut rdr(&bytes), Network::Main, &display_hash(), 1).unwrap_err();
            assert!(
                e.message().contains("unsupported dump version"),
                "version {}: {}",
                v,
                e
            );
        }
    }

    #[test]
    fn header_rejects_wrong_network() {
        let bytes = header_bytes(Network::Regtest.magic(), 2, hash_le(), 1);
        let e = read_header(&mut rdr(&bytes), Network::Main, &display_hash(), 1).unwrap_err();
        assert!(e.message().contains("different network"), "{}", e);
        // ... and accepts the matching one.
        read_header(&mut rdr(&bytes), Network::Regtest, &display_hash(), 1).unwrap();
    }

    #[test]
    fn header_rejects_mismatching_hash_and_count() {
        let bytes = header_bytes(Network::Main.magic(), 2, hash_le(), 7);
        let e = read_header(&mut rdr(&bytes), Network::Main, &"ab".repeat(32), 7).unwrap_err();
        assert!(e.message().contains("base block hash"), "{}", e);
        let e = read_header(&mut rdr(&bytes), Network::Main, &display_hash(), 8).unwrap_err();
        assert!(e.message().contains("coins"), "{}", e);
    }

    #[test]
    fn header_rejects_truncated_file() {
        let bytes = header_bytes(Network::Main.magic(), 2, hash_le(), 1);
        for cut in [0usize, 4, 6, 10, 42, 50] {
            let e = read_header(&mut rdr(&bytes[..cut]), Network::Main, &display_hash(), 1)
                .unwrap_err();
            assert!(
                e.message().contains("unexpected end of dump file"),
                "cut {}: {}",
                cut,
                e
            );
        }
    }

    /// One transaction with two P2PKH coins (n_size 0).
    fn body_two_coins() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&[0xaa; 32]); // txid (file order)
        v.extend(write_compact_size(2)); // 2 coins
                                         // coin 0: vout 0, height 100, coinbase, 50 BTC, P2PKH
        v.extend(write_compact_size(0));
        v.extend(write_varint(100 * 2 + 1));
        v.extend(write_varint(amount::compress_amount(5_000_000_000)));
        v.extend(write_varint(0));
        v.extend_from_slice(&[0x11; 20]);
        // coin 1: vout 7, height 101, not coinbase, 1 sat, P2SH
        v.extend(write_compact_size(7));
        v.extend(write_varint(101 * 2));
        v.extend(write_varint(amount::compress_amount(1)));
        v.extend(write_varint(1));
        v.extend_from_slice(&[0x22; 20]);
        v
    }

    #[test]
    fn body_reads_grouped_coins() {
        let body = body_two_coins();
        let mut br = BodyReader::new(rdr(&body), 2, 200);
        let mut batch = Batch::with_capacity(8);
        assert!(br.next_batch(&mut batch, 8).unwrap());
        assert_eq!(batch.coins.len(), 2);
        assert_eq!(br.coins_read(), 2);
        assert_eq!(br.total_sats(), 5_000_000_001);

        assert_eq!(br.max_script_len(), 25, "the P2PKH template is the longest");

        let c0 = batch.coins[0];
        assert_eq!(c0.txid, [0xaa; 32]);
        assert_eq!(c0.vout, 0);
        assert_eq!(c0.height, 100);
        assert!(c0.coinbase);
        assert_eq!(c0.value_sats, 5_000_000_000);
        assert_eq!(c0.n_size, 0);
        assert_eq!(batch.payload(&c0), &[0x11u8; 20]);

        let c1 = batch.coins[1];
        assert_eq!(c1.vout, 7);
        assert_eq!(c1.height, 101);
        assert!(!c1.coinbase);
        assert_eq!(c1.value_sats, 1);
        assert_eq!(c1.n_size, 1);
        assert_eq!(batch.payload(&c1), &[0x22u8; 20]);

        // Decompressed scripts.
        let mut out = Vec::new();
        decompress_coin_script(&c0, batch.payload(&c0), &mut out).unwrap();
        assert_eq!(
            out,
            hex::decode(format!("76a914{}88ac", "11".repeat(20))).unwrap()
        );
        decompress_coin_script(&c1, batch.payload(&c1), &mut out).unwrap();
        assert_eq!(
            out,
            hex::decode(format!("a914{}87", "22".repeat(20))).unwrap()
        );

        // No more coins.
        assert!(!br.next_batch(&mut batch, 8).unwrap());
    }

    #[test]
    fn body_respects_batch_size() {
        let body = body_two_coins();
        let mut br = BodyReader::new(rdr(&body), 2, 200);
        let mut batch = Batch::with_capacity(1);
        assert!(br.next_batch(&mut batch, 1).unwrap());
        assert_eq!(batch.coins.len(), 1);
        assert!(br.next_batch(&mut batch, 1).unwrap());
        assert_eq!(batch.coins.len(), 1);
        assert!(!br.next_batch(&mut batch, 1).unwrap());
    }

    #[test]
    fn body_rejects_trailing_bytes() {
        let mut body = body_two_coins();
        body.push(0x00);
        let mut br = BodyReader::new(rdr(&body), 2, 200);
        let mut batch = Batch::with_capacity(8);
        let e = br.next_batch(&mut batch, 8).unwrap_err();
        assert!(e.message().contains("trailing bytes"), "{}", e);
    }

    #[test]
    fn body_rejects_truncation() {
        let body = body_two_coins();
        for cut in 1..body.len() {
            let mut br = BodyReader::new(rdr(&body[..cut]), 2, 200);
            let mut batch = Batch::with_capacity(8);
            assert!(
                br.next_batch(&mut batch, 8).is_err(),
                "truncating to {} bytes must fail",
                cut
            );
        }
    }

    #[test]
    fn body_rejects_height_above_base() {
        let body = body_two_coins();
        let mut br = BodyReader::new(rdr(&body), 2, 100);
        let mut batch = Batch::with_capacity(8);
        let e = br.next_batch(&mut batch, 8).unwrap_err();
        assert!(
            e.message().contains("above the dump's base height"),
            "{}",
            e
        );
    }

    #[test]
    fn body_rejects_amount_above_max_money() {
        let mut v = Vec::new();
        v.extend_from_slice(&[0xaa; 32]);
        v.extend(write_compact_size(1));
        v.extend(write_compact_size(0));
        v.extend(write_varint(2));
        // 21_000_001 BTC
        v.extend(write_varint(amount::compress_amount(2_100_000_100_000_000)));
        v.extend(write_varint(0));
        v.extend_from_slice(&[0x11; 20]);
        let mut br = BodyReader::new(rdr(&v), 1, 100);
        let mut batch = Batch::with_capacity(8);
        let e = br.next_batch(&mut batch, 8).unwrap_err();
        assert!(e.message().contains("above MAX_MONEY"), "{}", e);
    }

    #[test]
    fn body_rejects_zero_coin_group() {
        let mut v = Vec::new();
        v.extend_from_slice(&[0xaa; 32]);
        v.extend(write_compact_size(0));
        let mut br = BodyReader::new(rdr(&v), 1, 100);
        let mut batch = Batch::with_capacity(8);
        let e = br.next_batch(&mut batch, 8).unwrap_err();
        assert!(e.message().contains("announces 0 coins"), "{}", e);
    }

    #[test]
    fn body_rejects_group_longer_than_remaining_coins() {
        let mut v = Vec::new();
        v.extend_from_slice(&[0xaa; 32]);
        v.extend(write_compact_size(5));
        let mut br = BodyReader::new(rdr(&v), 2, 100);
        let mut batch = Batch::with_capacity(8);
        let e = br.next_batch(&mut batch, 8).unwrap_err();
        assert!(e.message().contains("only 2 are left"), "{}", e);
    }

    #[test]
    fn oversized_script_becomes_op_return() {
        let big = (script::MAX_SCRIPT_SIZE + 1) as usize;
        let mut v = Vec::new();
        v.extend_from_slice(&[0xbb; 32]);
        v.extend(write_compact_size(1));
        v.extend(write_compact_size(0));
        v.extend(write_varint(4));
        v.extend(write_varint(amount::compress_amount(1000)));
        v.extend(write_varint(
            big as u64 + u64::from(script::N_SPECIAL_SCRIPTS),
        ));
        v.extend(std::iter::repeat_n(0x51, big));
        let mut br = BodyReader::new(rdr(&v), 1, 100);
        let mut batch = Batch::with_capacity(8);
        assert!(br.next_batch(&mut batch, 8).unwrap());
        assert_eq!(br.oversized_scripts(), 1);
        assert_eq!(
            br.max_script_len(),
            1,
            "an oversized script becomes OP_RETURN"
        );
        let c = batch.coins[0];
        assert!(c.oversized);
        let mut out = Vec::new();
        decompress_coin_script(&c, batch.payload(&c), &mut out).unwrap();
        assert_eq!(out, vec![0x6a]);
    }

    #[test]
    fn raw_script_at_max_size_is_kept() {
        let len = script::MAX_SCRIPT_SIZE as usize;
        let mut v = Vec::new();
        v.extend_from_slice(&[0xbb; 32]);
        v.extend(write_compact_size(1));
        v.extend(write_compact_size(0));
        v.extend(write_varint(4));
        v.extend(write_varint(amount::compress_amount(1000)));
        v.extend(write_varint(
            len as u64 + u64::from(script::N_SPECIAL_SCRIPTS),
        ));
        v.extend(std::iter::repeat_n(0x51, len));
        let mut br = BodyReader::new(rdr(&v), 1, 100);
        let mut batch = Batch::with_capacity(8);
        assert!(br.next_batch(&mut batch, 8).unwrap());
        assert_eq!(br.oversized_scripts(), 0);
        assert_eq!(br.max_script_len() as usize, len);
        let c = batch.coins[0];
        assert!(!c.oversized);
        assert_eq!(c.script_len as usize, len);
    }

    #[test]
    fn txid_byte_order_round_trips() {
        let file_order: [u8; 32] =
            hex::decode("9c9e3f1d2a3b4c5d6e7f8091a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5")
                .unwrap()
                .try_into()
                .unwrap();
        let display = reverse_hash(&file_order);
        assert_eq!(
            hex::encode(display),
            "d5c4b3a291807f6e5d4c3b2a1908f7e6d5c4b3a291807f6e5d4c3b2a1d3f9e9c"
        );
        assert_eq!(reverse_hash(&display), file_order);
        // A known mainnet genesis coinbase txid, to make the direction explicit.
        let display_hex = "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b";
        let mut file: [u8; 32] = hex::decode(display_hex).unwrap().try_into().unwrap();
        file.reverse();
        assert_eq!(
            hex::encode(file),
            "3ba3edfd7a7b12b27ac72c3e67768f617fc81bc3888a51323a9fb8aa4b1e5e4a"
        );
        assert_eq!(hex::encode(reverse_hash(&file)), display_hex);
    }

    #[test]
    fn dump_reader_skip_and_eof() {
        let mut r = rdr(&[1, 2, 3, 4, 5]);
        r.skip(3).unwrap();
        assert_eq!(r.pos(), 3);
        assert!(!r.at_eof().unwrap());
        assert_eq!(r.pos(), 4);
        assert_eq!(r.read_u8().unwrap(), 5);
        assert!(r.at_eof().unwrap());
        assert!(r.skip(1).is_err());
    }
}
