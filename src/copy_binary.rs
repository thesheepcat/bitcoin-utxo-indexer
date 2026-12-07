//! PostgreSQL binary `COPY` encoding (SPEC §11, without the `script_type` and
//! `address` columns).
//!
//! The decoder workers build rows in this format so that encoding runs in
//! parallel; the writer task only forwards bytes.

/// `"PGCOPY\n\377\r\n\0"`, the binary COPY file signature.
pub const SIGNATURE: [u8; 11] = [
    0x50, 0x47, 0x43, 0x4f, 0x50, 0x59, 0x0a, 0xff, 0x0d, 0x0a, 0x00,
];

/// Number of columns in the COPY column list (SPEC §9 P4+P5).
pub const FIELD_COUNT: i16 = 7;

/// Seconds between the Unix epoch and PostgreSQL's 2000-01-01 epoch.
pub const PG_EPOCH_OFFSET_SECS: i64 = 946_684_800;

/// The 19-byte binary COPY file header: signature, flags, header extension.
pub fn file_header() -> [u8; 19] {
    let mut out = [0u8; 19];
    out[..11].copy_from_slice(&SIGNATURE);
    // flags = 0, header extension area length = 0
    out
}

/// The 2-byte binary COPY file trailer.
pub fn file_trailer() -> [u8; 2] {
    (-1i16).to_be_bytes()
}

/// Convert Unix seconds to PostgreSQL `timestamptz` microseconds.
pub fn unix_secs_to_pg_micros(unix_secs: i64) -> i64 {
    (unix_secs - PG_EPOCH_OFFSET_SECS) * 1_000_000
}

/// One row's worth of values, in the order of the COPY column list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row<'a> {
    pub value_sats: u64,
    /// Unix timestamp of the block header at `height`.
    pub created_at_unix: u32,
    pub height: u32,
    pub vout: u32,
    pub coinbase: bool,
    /// 32 bytes in display (explorer) byte order.
    pub txid_display: &'a [u8; 32],
    pub script_pubkey: &'a [u8],
}

/// Append one row in PostgreSQL binary COPY format.
pub fn write_row(out: &mut Vec<u8>, row: &Row<'_>) {
    out.extend_from_slice(&FIELD_COUNT.to_be_bytes());

    // value_sats: bigint
    push_field(out, &(row.value_sats as i64).to_be_bytes());

    // created_at: timestamptz, microseconds since 2000-01-01T00:00:00Z
    let micros = unix_secs_to_pg_micros(i64::from(row.created_at_unix));
    push_field(out, &micros.to_be_bytes());

    // height: integer
    push_field(out, &(row.height as i32).to_be_bytes());

    // vout: integer
    push_field(out, &(row.vout as i32).to_be_bytes());

    // coinbase: boolean
    push_field(out, &[u8::from(row.coinbase)]);

    // txid: bytea, display order
    push_field(out, row.txid_display);

    // script_pubkey: bytea
    push_field(out, row.script_pubkey);
}

#[inline]
fn push_field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
    out.extend_from_slice(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_trailer_are_byte_exact() {
        let h = file_header();
        assert_eq!(hex::encode(h), "5047434f50590aff0d0a000000000000000000");
        assert_eq!(h.len(), 19);
        assert_eq!(hex::encode(file_trailer()), "ffff");
    }

    #[test]
    fn epoch_conversion() {
        // 2000-01-01T00:00:00Z is PostgreSQL's zero.
        assert_eq!(unix_secs_to_pg_micros(946_684_800), 0);
        // The Unix epoch is 946684800 seconds earlier.
        assert_eq!(unix_secs_to_pg_micros(0), -946_684_800_000_000);
        // Bitcoin's genesis block header time.
        assert_eq!(
            unix_secs_to_pg_micros(1_231_006_505),
            (1_231_006_505i64 - 946_684_800) * 1_000_000
        );
        // A 2026 timestamp.
        assert_eq!(unix_secs_to_pg_micros(1_796_000_000), 849_315_200_000_000);
    }

    #[test]
    fn row_is_byte_exact() {
        let txid: [u8; 32] =
            hex::decode("4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b")
                .unwrap()
                .try_into()
                .unwrap();
        let spk = hex::decode("76a914000102030405060708090a0b0c0d0e0f1011121388ac").unwrap();
        let row = Row {
            value_sats: 5_000_000_000,
            created_at_unix: 1_231_006_505,
            height: 0,
            vout: 0,
            coinbase: true,
            txid_display: &txid,
            script_pubkey: &spk,
        };
        let mut out = Vec::new();
        write_row(&mut out, &row);

        let mut expect = Vec::new();
        expect.extend_from_slice(&7i16.to_be_bytes());
        expect.extend_from_slice(&8i32.to_be_bytes());
        expect.extend_from_slice(&5_000_000_000i64.to_be_bytes());
        expect.extend_from_slice(&8i32.to_be_bytes());
        expect.extend_from_slice(&((1_231_006_505i64 - 946_684_800) * 1_000_000).to_be_bytes());
        expect.extend_from_slice(&4i32.to_be_bytes());
        expect.extend_from_slice(&0i32.to_be_bytes());
        expect.extend_from_slice(&4i32.to_be_bytes());
        expect.extend_from_slice(&0i32.to_be_bytes());
        expect.extend_from_slice(&1i32.to_be_bytes());
        expect.push(0x01);
        expect.extend_from_slice(&32i32.to_be_bytes());
        expect.extend_from_slice(&txid);
        expect.extend_from_slice(&(spk.len() as i32).to_be_bytes());
        expect.extend_from_slice(&spk);

        assert_eq!(hex::encode(&out), hex::encode(&expect));
        // No NULL marker may appear: every column is NOT NULL.
        assert!(
            !out.windows(4).any(|w| w == (-1i32).to_be_bytes()),
            "a -1 field length means NULL, which no column allows any more"
        );
    }

    #[test]
    fn extreme_values_round_trip_into_their_column_types() {
        let txid = [0xffu8; 32];
        let spk = hex::decode("51024e73").unwrap();
        let row = Row {
            value_sats: 2_100_000_000_000_000,
            created_at_unix: 946_684_800,
            height: 1_000_000,
            vout: 2_147_483_647,
            coinbase: false,
            txid_display: &txid,
            script_pubkey: &spk,
        };
        let mut out = Vec::new();
        write_row(&mut out, &row);

        let mut expect = Vec::new();
        expect.extend_from_slice(&7i16.to_be_bytes());
        expect.extend_from_slice(&8i32.to_be_bytes());
        expect.extend_from_slice(&2_100_000_000_000_000i64.to_be_bytes());
        expect.extend_from_slice(&8i32.to_be_bytes());
        expect.extend_from_slice(&0i64.to_be_bytes()); // PostgreSQL epoch
        expect.extend_from_slice(&4i32.to_be_bytes());
        expect.extend_from_slice(&1_000_000i32.to_be_bytes());
        expect.extend_from_slice(&4i32.to_be_bytes());
        expect.extend_from_slice(&2_147_483_647i32.to_be_bytes());
        expect.extend_from_slice(&1i32.to_be_bytes());
        expect.push(0x00);
        expect.extend_from_slice(&32i32.to_be_bytes());
        expect.extend_from_slice(&txid);
        expect.extend_from_slice(&4i32.to_be_bytes());
        expect.extend_from_slice(&spk);

        assert_eq!(hex::encode(&out), hex::encode(&expect));
    }

    #[test]
    fn empty_script_encodes_as_a_zero_length_field() {
        let txid = [0u8; 32];
        let row = Row {
            value_sats: 1,
            created_at_unix: 1_000_000_000,
            height: 1,
            vout: 0,
            coinbase: false,
            txid_display: &txid,
            script_pubkey: &[],
        };
        let mut out = Vec::new();
        write_row(&mut out, &row);
        // The last field is the script: a zero length and nothing after it.
        assert!(out.ends_with(&0i32.to_be_bytes()));
    }

    #[test]
    fn rows_concatenate_without_separators() {
        let txid = [0u8; 32];
        let row = Row {
            value_sats: 1,
            created_at_unix: 1_000_000_000,
            height: 1,
            vout: 0,
            coinbase: false,
            txid_display: &txid,
            script_pubkey: &[0x6a],
        };
        let mut one = Vec::new();
        write_row(&mut one, &row);
        let mut two = Vec::new();
        write_row(&mut two, &row);
        write_row(&mut two, &row);
        assert_eq!(two.len(), one.len() * 2);
        assert_eq!(&two[..one.len()], &one[..]);
        assert_eq!(&two[one.len()..], &one[..]);
    }
}
