//! Script decompression (SPEC §10.4).
//!
//! Ported from Bitcoin Core 32.1 `src/compressor.h` (`ScriptCompression`) and
//! `src/compressor.cpp` (`DecompressScript`, `GetSpecialScriptSize`).

use super::DecodeError;

/// `ScriptCompression::nSpecialScripts` from Core's `src/compressor.h`.
pub const N_SPECIAL_SCRIPTS: u32 = 6;

/// `MAX_SCRIPT_SIZE` from Core's `src/script/script.h`.
pub const MAX_SCRIPT_SIZE: u32 = 10_000;

// Opcodes used by the decompressed templates.
const OP_DUP: u8 = 0x76;
const OP_HASH160: u8 = 0xa9;
const OP_EQUAL: u8 = 0x87;
const OP_EQUALVERIFY: u8 = 0x88;
const OP_CHECKSIG: u8 = 0xac;
/// `OP_RETURN`, the one-byte script Core substitutes for an oversized script.
pub const OP_RETURN: u8 = 0x6a;

/// `GetSpecialScriptSize`: how many payload bytes follow a special `n_size`.
pub fn special_script_size(n_size: u32) -> Option<usize> {
    match n_size {
        0 | 1 => Some(20),
        2..=5 => Some(32),
        _ => None,
    }
}

/// `DecompressScript` for the special sizes 0..=5, writing into `out`.
///
/// `payload` must be exactly [`special_script_size`] bytes long.
pub fn decompress_special(
    n_size: u32,
    payload: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), DecodeError> {
    out.clear();
    match n_size {
        // P2PKH: OP_DUP OP_HASH160 <20> OP_EQUALVERIFY OP_CHECKSIG
        0 => {
            debug_assert_eq!(payload.len(), 20);
            out.reserve(25);
            out.extend_from_slice(&[OP_DUP, OP_HASH160, 20]);
            out.extend_from_slice(payload);
            out.extend_from_slice(&[OP_EQUALVERIFY, OP_CHECKSIG]);
            Ok(())
        }
        // P2SH: OP_HASH160 <20> OP_EQUAL
        1 => {
            debug_assert_eq!(payload.len(), 20);
            out.reserve(23);
            out.extend_from_slice(&[OP_HASH160, 20]);
            out.extend_from_slice(payload);
            out.push(OP_EQUAL);
            Ok(())
        }
        // P2PK with a compressed key: <33: n_size || X> OP_CHECKSIG
        2 | 3 => {
            debug_assert_eq!(payload.len(), 32);
            out.reserve(35);
            out.push(33);
            out.push(n_size as u8);
            out.extend_from_slice(payload);
            out.push(OP_CHECKSIG);
            Ok(())
        }
        // P2PK with an uncompressed key: <65: 04 || X || Y> OP_CHECKSIG
        4 | 5 => {
            debug_assert_eq!(payload.len(), 32);
            let mut compressed = [0u8; 33];
            compressed[0] = (n_size - 2) as u8;
            compressed[1..].copy_from_slice(payload);
            let uncompressed = decompress_pubkey(&compressed)?;
            out.reserve(67);
            out.push(65);
            out.extend_from_slice(&uncompressed);
            out.push(OP_CHECKSIG);
            Ok(())
        }
        _ => Err(DecodeError::new(format!(
            "internal error: n_size {} is not a special script size",
            n_size
        ))),
    }
}

/// Decompress a compressed secp256k1 point into its 65-byte uncompressed form.
///
/// Core does this with `CPubKey::Decompress()`, which uses libsecp256k1; the
/// `secp256k1` crate wraps the same library.
fn decompress_pubkey(compressed: &[u8; 33]) -> Result<[u8; 65], DecodeError> {
    let key = secp256k1::PublicKey::from_slice(compressed).map_err(|e| {
        DecodeError::new(format!(
            "cannot decompress public key {}: {}",
            hex::encode(compressed),
            e
        ))
    })?;
    Ok(key.serialize_uncompressed())
}

/// The outcome of reading a compressed script's size field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptForm {
    /// `n_size` 0..=5: a special form with a fixed-size payload.
    Special { n_size: u32, payload_len: usize },
    /// `n_size` >= 6 and `n_size - 6 <= MAX_SCRIPT_SIZE`: the script as stored.
    Raw { len: usize },
    /// `n_size - 6 > MAX_SCRIPT_SIZE`: Core reads and ignores the bytes and
    /// substitutes a one-byte `OP_RETURN` script.
    Oversized { skip: u64 },
}

/// How many bytes the decompressed scriptPubKey of this form occupies.
pub fn decompressed_len(form: ScriptForm) -> usize {
    match form {
        ScriptForm::Special { n_size, .. } => match n_size {
            0 => 25,     // OP_DUP OP_HASH160 <20> OP_EQUALVERIFY OP_CHECKSIG
            1 => 23,     // OP_HASH160 <20> OP_EQUAL
            2 | 3 => 35, // <33: compressed key> OP_CHECKSIG
            _ => 67,     // <65: uncompressed key> OP_CHECKSIG
        },
        ScriptForm::Raw { len } => len,
        // Core substitutes a one-byte OP_RETURN.
        ScriptForm::Oversized { .. } => 1,
    }
}

/// Classify a compressed script's `n_size` field, mirroring
/// `ScriptCompression::Unser`.
pub fn script_form(n_size: u32) -> ScriptForm {
    if n_size < N_SPECIAL_SCRIPTS {
        ScriptForm::Special {
            n_size,
            payload_len: special_script_size(n_size).expect("n_size < 6"),
        }
    } else {
        let len = n_size - N_SPECIAL_SCRIPTS;
        if len > MAX_SCRIPT_SIZE {
            ScriptForm::Oversized {
                skip: u64::from(len),
            }
        } else {
            ScriptForm::Raw { len: len as usize }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(n_size: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        decompress_special(n_size, payload, &mut out).expect("decompresses");
        out
    }

    #[test]
    fn n_size_0_is_p2pkh() {
        let h = [0x11u8; 20];
        let s = dec(0, &h);
        assert_eq!(s.len(), 25);
        assert_eq!(&s[0..3], &[0x76, 0xa9, 0x14]);
        assert_eq!(&s[3..23], &h);
        assert_eq!(&s[23..], &[0x88, 0xac]);
    }

    #[test]
    fn n_size_1_is_p2sh() {
        let h = [0x22u8; 20];
        let s = dec(1, &h);
        assert_eq!(s.len(), 23);
        assert_eq!(&s[0..2], &[0xa9, 0x14]);
        assert_eq!(&s[2..22], &h);
        assert_eq!(s[22], 0x87);
    }

    #[test]
    fn n_size_2_and_3_are_compressed_p2pk() {
        // A real compressed public key (the secp256k1 generator point).
        let x = hex::decode("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .unwrap();
        for n_size in [2u32, 3] {
            let s = dec(n_size, &x);
            assert_eq!(s.len(), 35);
            assert_eq!(s[0], 33);
            assert_eq!(s[1], n_size as u8);
            assert_eq!(&s[2..34], &x[..]);
            assert_eq!(s[34], 0xac);
        }
    }

    #[test]
    fn n_size_4_and_5_decompress_the_point() {
        // The generator point G of secp256k1.
        let gx = hex::decode("79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798")
            .unwrap();
        let gy = hex::decode("483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8")
            .unwrap();
        // G has an even Y, so prefix 0x02 (n_size 4) must give exactly G.
        let s = dec(4, &gx);
        assert_eq!(s.len(), 67);
        assert_eq!(s[0], 65);
        assert_eq!(s[1], 0x04);
        assert_eq!(&s[2..34], &gx[..]);
        assert_eq!(&s[34..66], &gy[..]);
        assert_eq!(s[66], 0xac);

        // n_size 5 asks for the odd-Y point with the same X: Y' = p - Y.
        let s = dec(5, &gx);
        assert_eq!(s.len(), 67);
        assert_eq!(s[1], 0x04);
        assert_eq!(&s[2..34], &gx[..]);
        let p = hex::decode("fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f")
            .unwrap();
        let expected_y = sub_be(&p, &gy);
        assert_eq!(&s[34..66], &expected_y[..]);
        assert!(s[65] & 1 == 1, "Y must be odd for n_size 5");
    }

    /// 256-bit big-endian subtraction, for the Y-parity test above.
    fn sub_be(a: &[u8], b: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        let mut borrow = 0i32;
        for i in (0..32).rev() {
            let mut d = a[i] as i32 - b[i] as i32 - borrow;
            if d < 0 {
                d += 256;
                borrow = 1;
            } else {
                borrow = 0;
            }
            out[i] = d as u8;
        }
        out
    }

    #[test]
    fn n_size_4_rejects_a_point_not_on_the_curve() {
        // X = 5 is not the x-coordinate of any curve point: 5^3 + 7 is not a
        // quadratic residue modulo the secp256k1 field prime.
        let mut x = [0u8; 32];
        x[31] = 5;
        let mut out = Vec::new();
        assert!(decompress_special(4, &x, &mut out).is_err());
        assert!(decompress_special(5, &x, &mut out).is_err());
    }

    #[test]
    fn special_script_sizes() {
        assert_eq!(special_script_size(0), Some(20));
        assert_eq!(special_script_size(1), Some(20));
        assert_eq!(special_script_size(2), Some(32));
        assert_eq!(special_script_size(3), Some(32));
        assert_eq!(special_script_size(4), Some(32));
        assert_eq!(special_script_size(5), Some(32));
        assert_eq!(special_script_size(6), None);
    }

    #[test]
    fn decompressed_lengths_match_the_templates() {
        let cases = [(0u32, 25usize), (1, 23), (2, 35), (3, 35), (4, 67), (5, 67)];
        for (n_size, len) in cases {
            assert_eq!(
                decompressed_len(script_form(n_size)),
                len,
                "n_size {}",
                n_size
            );
            // Cross-check against what decompress_special actually produces.
            let payload = vec![0u8; special_script_size(n_size).unwrap()];
            if n_size >= 4 {
                continue; // needs a point on the curve; covered above
            }
            let mut out = Vec::new();
            decompress_special(n_size, &payload, &mut out).unwrap();
            assert_eq!(out.len(), len, "n_size {}", n_size);
        }
        assert_eq!(decompressed_len(script_form(6)), 0);
        assert_eq!(decompressed_len(script_form(28)), 22); // P2WPKH
        assert_eq!(decompressed_len(script_form(40)), 34); // P2TR
        assert_eq!(
            decompressed_len(script_form(MAX_SCRIPT_SIZE + N_SPECIAL_SCRIPTS)),
            MAX_SCRIPT_SIZE as usize
        );
        assert_eq!(
            decompressed_len(script_form(MAX_SCRIPT_SIZE + N_SPECIAL_SCRIPTS + 1)),
            1
        );
    }

    #[test]
    fn script_form_classification() {
        assert_eq!(
            script_form(0),
            ScriptForm::Special {
                n_size: 0,
                payload_len: 20
            }
        );
        assert_eq!(
            script_form(5),
            ScriptForm::Special {
                n_size: 5,
                payload_len: 32
            }
        );
        assert_eq!(script_form(6), ScriptForm::Raw { len: 0 });
        // A P2WPKH script is 22 bytes: n_size = 22 + 6 = 28.
        assert_eq!(script_form(28), ScriptForm::Raw { len: 22 });
        // A P2TR script is 34 bytes: n_size = 34 + 6 = 40.
        assert_eq!(script_form(40), ScriptForm::Raw { len: 34 });
        // Exactly MAX_SCRIPT_SIZE is still a raw script.
        assert_eq!(
            script_form(MAX_SCRIPT_SIZE + N_SPECIAL_SCRIPTS),
            ScriptForm::Raw {
                len: MAX_SCRIPT_SIZE as usize
            }
        );
        // One more byte and Core substitutes OP_RETURN.
        assert_eq!(
            script_form(MAX_SCRIPT_SIZE + N_SPECIAL_SCRIPTS + 1),
            ScriptForm::Oversized {
                skip: u64::from(MAX_SCRIPT_SIZE) + 1
            }
        );
        assert_eq!(
            script_form(u32::MAX - 1),
            ScriptForm::Oversized {
                skip: u64::from(u32::MAX - 1 - N_SPECIAL_SCRIPTS)
            }
        );
    }
}
