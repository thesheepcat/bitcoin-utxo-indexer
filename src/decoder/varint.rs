//! Bitcoin Core's `CompactSize` and `VARINT` integer encodings (SPEC §10.3).
//!
//! Ported from Bitcoin Core 32.1 `src/serialize.h` (`ReadCompactSize`,
//! `ReadVarInt`). Verified against that file and against
//! `contrib/utxo-tools/utxo_to_sqlite.py`.

use std::io::Read;

use super::{DecodeError, DumpReader};

/// `MAX_SIZE` from Core's `src/serialize.h`: the range check applied by
/// `ReadCompactSize` by default.
pub const MAX_SIZE: u64 = 0x0200_0000;

/// `ReadCompactSize`: Bitcoin's standard variable-length integer.
///
/// A first byte below `0xfd` is the value itself; `0xfd` means the next two
/// bytes (little-endian), `0xfe` the next four, `0xff` the next eight.
/// Non-canonical encodings and values above [`MAX_SIZE`] are rejected.
pub fn read_compact_size<R: Read>(r: &mut DumpReader<R>) -> Result<u64, DecodeError> {
    let at = r.pos();
    let first = r.read_u8()?;
    let value = match first {
        0..=0xfc => u64::from(first),
        0xfd => {
            let v = u64::from(u16::from_le_bytes(r.read_array::<2>()?));
            if v < 253 {
                return Err(DecodeError::new(format!(
                    "non-canonical CompactSize at offset {}: 0xfd prefix for value {}",
                    at, v
                )));
            }
            v
        }
        0xfe => {
            let v = u64::from(u32::from_le_bytes(r.read_array::<4>()?));
            if v < 0x1_0000 {
                return Err(DecodeError::new(format!(
                    "non-canonical CompactSize at offset {}: 0xfe prefix for value {}",
                    at, v
                )));
            }
            v
        }
        _ => {
            let v = u64::from_le_bytes(r.read_array::<8>()?);
            if v < 0x1_0000_0000 {
                return Err(DecodeError::new(format!(
                    "non-canonical CompactSize at offset {}: 0xff prefix for value {}",
                    at, v
                )));
            }
            v
        }
    };
    if value > MAX_SIZE {
        return Err(DecodeError::new(format!(
            "CompactSize at offset {} is too large: {} > {}",
            at, value, MAX_SIZE
        )));
    }
    Ok(value)
}

/// `ReadVarInt<I = uint64_t>`: Core's MSB base-128 encoding with an offset.
pub fn read_varint_u64<R: Read>(r: &mut DumpReader<R>) -> Result<u64, DecodeError> {
    read_varint(r, u64::MAX)
}

/// `ReadVarInt<I = uint32_t>`: the same encoding, with `uint32_t` overflow limits.
///
/// Core serialises the `(height, coinbase)` code and the compressed script size
/// as `unsigned int`, so overflow is detected against `u32::MAX`.
pub fn read_varint_u32<R: Read>(r: &mut DumpReader<R>) -> Result<u32, DecodeError> {
    read_varint(r, u64::from(u32::MAX)).map(|v| v as u32)
}

fn read_varint<R: Read>(r: &mut DumpReader<R>, max: u64) -> Result<u64, DecodeError> {
    let at = r.pos();
    let mut n: u64 = 0;
    loop {
        let b = r.read_u8()?;
        if n > (max >> 7) {
            return Err(DecodeError::new(format!(
                "VARINT at offset {} is too large",
                at
            )));
        }
        n = (n << 7) | u64::from(b & 0x7f);
        if b & 0x80 != 0 {
            if n == max {
                return Err(DecodeError::new(format!(
                    "VARINT at offset {} is too large",
                    at
                )));
            }
            n += 1;
        } else {
            return Ok(n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rdr(bytes: &[u8]) -> DumpReader<std::io::Cursor<Vec<u8>>> {
        DumpReader::new(std::io::Cursor::new(bytes.to_vec()))
    }

    /// `WriteVarInt` from Core's `src/serialize.h`, for round-trip tests.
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
        let mut out = Vec::with_capacity(len + 1);
        loop {
            out.push(tmp[len]);
            if len == 0 {
                break;
            }
            len -= 1;
        }
        out
    }

    /// `WriteCompactSize` from Core's `src/serialize.h`.
    fn write_compact_size(n: u64) -> Vec<u8> {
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

    #[test]
    fn compact_size_known_encodings() {
        assert_eq!(read_compact_size(&mut rdr(&[0x00])).unwrap(), 0);
        assert_eq!(read_compact_size(&mut rdr(&[0x01])).unwrap(), 1);
        assert_eq!(read_compact_size(&mut rdr(&[0xfc])).unwrap(), 252);
        assert_eq!(
            read_compact_size(&mut rdr(&[0xfd, 0xfd, 0x00])).unwrap(),
            253
        );
        assert_eq!(
            read_compact_size(&mut rdr(&[0xfd, 0xff, 0xff])).unwrap(),
            65535
        );
        assert_eq!(
            read_compact_size(&mut rdr(&[0xfe, 0x00, 0x00, 0x01, 0x00])).unwrap(),
            65536
        );
        assert_eq!(
            read_compact_size(&mut rdr(&[0xfe, 0x00, 0x00, 0x00, 0x02])).unwrap(),
            MAX_SIZE
        );
    }

    #[test]
    fn compact_size_round_trips() {
        for n in [
            0u64, 1, 12, 252, 253, 254, 65535, 65536, 1_000_000, MAX_SIZE,
        ] {
            let enc = write_compact_size(n);
            assert_eq!(read_compact_size(&mut rdr(&enc)).unwrap(), n, "n = {}", n);
        }
    }

    #[test]
    fn compact_size_rejects_non_canonical() {
        // 0xfd prefix for a value < 253
        assert!(read_compact_size(&mut rdr(&[0xfd, 0x00, 0x00])).is_err());
        assert!(read_compact_size(&mut rdr(&[0xfd, 0xfc, 0x00])).is_err());
        // 0xfe prefix for a value < 0x10000
        assert!(read_compact_size(&mut rdr(&[0xfe, 0xff, 0xff, 0x00, 0x00])).is_err());
        // 0xff prefix for a value < 0x100000000
        assert!(read_compact_size(&mut rdr(&[
            0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00
        ]))
        .is_err());
    }

    #[test]
    fn compact_size_rejects_out_of_range() {
        // MAX_SIZE + 1
        assert!(read_compact_size(&mut rdr(&[0xfe, 0x01, 0x00, 0x00, 0x02])).is_err());
        assert!(read_compact_size(&mut rdr(&[
            0xff, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00
        ]))
        .is_err());
    }

    #[test]
    fn compact_size_rejects_truncated() {
        assert!(read_compact_size(&mut rdr(&[])).is_err());
        assert!(read_compact_size(&mut rdr(&[0xfd, 0x01])).is_err());
        assert!(read_compact_size(&mut rdr(&[0xfe, 0x01, 0x02])).is_err());
        assert!(read_compact_size(&mut rdr(&[0xff, 0x01])).is_err());
    }

    #[test]
    fn varint_known_encodings() {
        // Core's VARINT: 0..=0x7f is a single byte.
        assert_eq!(read_varint_u64(&mut rdr(&[0x00])).unwrap(), 0);
        assert_eq!(read_varint_u64(&mut rdr(&[0x7f])).unwrap(), 0x7f);
        // 0x80 is 128 encoded as two bytes: 0x80 0x00
        assert_eq!(read_varint_u64(&mut rdr(&[0x80, 0x00])).unwrap(), 128);
        assert_eq!(read_varint_u64(&mut rdr(&[0x80, 0x7f])).unwrap(), 255);
        assert_eq!(read_varint_u64(&mut rdr(&[0x81, 0x00])).unwrap(), 256);
        assert_eq!(read_varint_u64(&mut rdr(&[0xff, 0x7f])).unwrap(), 16511);
        assert_eq!(
            read_varint_u64(&mut rdr(&[0x80, 0x80, 0x00])).unwrap(),
            16512
        );
    }

    #[test]
    fn varint_round_trips() {
        for n in [
            0u64,
            1,
            127,
            128,
            255,
            256,
            16511,
            16512,
            1_000_000,
            2_100_000_000_000_000,
            u32::MAX as u64,
            u64::MAX - 1,
        ] {
            let enc = write_varint(n);
            assert_eq!(read_varint_u64(&mut rdr(&enc)).unwrap(), n, "n = {}", n);
        }
        for h in [0u32, 1, 209_999, 210_000, 840_000, 1_000_000, u32::MAX - 1] {
            let code = u64::from(h) * 2;
            let enc = write_varint(code);
            assert_eq!(read_varint_u64(&mut rdr(&enc)).unwrap(), code);
        }
    }

    #[test]
    fn varint_u32_rejects_overflow() {
        // The whole u32 range is representable, exactly as in Core: the
        // `n == max` guard only fires on a continuation byte.
        let enc = write_varint(u64::from(u32::MAX) - 1);
        assert_eq!(read_varint_u32(&mut rdr(&enc)).unwrap(), u32::MAX - 1);
        let enc = write_varint(u64::from(u32::MAX));
        assert_eq!(read_varint_u32(&mut rdr(&enc)).unwrap(), u32::MAX);
        // Anything above it must be rejected rather than wrapping.
        for n in [
            u64::from(u32::MAX) + 1,
            u64::from(u32::MAX) + 2,
            u64::from(u32::MAX) * 2,
            u64::MAX - 1,
        ] {
            let enc = write_varint(n);
            assert!(
                read_varint_u32(&mut rdr(&enc)).is_err(),
                "{} must overflow a u32 VARINT",
                n
            );
        }
        // Endless continuation bytes must not loop forever.
        assert!(read_varint_u32(&mut rdr(&[0xff; 16])).is_err());
    }

    #[test]
    fn varint_u64_rejects_overflow() {
        let enc = write_varint(u64::MAX - 1);
        assert_eq!(read_varint_u64(&mut rdr(&enc)).unwrap(), u64::MAX - 1);
        let enc = write_varint(u64::MAX);
        assert_eq!(read_varint_u64(&mut rdr(&enc)).unwrap(), u64::MAX);
        // Endless 0xff continuation bytes must not loop forever or wrap.
        let endless = vec![0xff; 16];
        assert!(read_varint_u64(&mut rdr(&endless)).is_err());
    }

    #[test]
    fn varint_rejects_truncated() {
        assert!(read_varint_u64(&mut rdr(&[])).is_err());
        assert!(read_varint_u64(&mut rdr(&[0x80])).is_err());
        assert!(read_varint_u64(&mut rdr(&[0x80, 0x80])).is_err());
    }
}
