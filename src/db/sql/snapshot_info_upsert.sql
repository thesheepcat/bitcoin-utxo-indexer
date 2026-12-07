-- The single row describing the live snapshot, written inside P7's swap
-- transaction so it commits atomically with the table it describes.
--
-- The two timestamps are cast `::text::timestamptz`, not `::timestamptz`.
-- `$n::timestamptz` makes the server report parameter n's type as
-- `timestamp with time zone` at Parse time, and tokio-postgres then refuses to
-- serialize our RFC 3339 `String` into it -- a client-side failure ("error
-- serializing parameter 0") that never reaches the server, because `String`'s
-- `ToSql` accepts only text-like types. The inner `::text` types the parameter
-- as `text`, so the string is sent as-is and PostgreSQL's own timestamptz
-- parser converts it. `util::parse_rfc3339` normalises to UTC with a trailing
-- `Z`, which is an absolute instant, so the result does not depend on the
-- session's TimeZone.
INSERT INTO utxoset.snapshot_info
  (id, snapshot_taken_at, block_height, block_hash, block_time,
   utxo_count, total_sats, load_finished_at, bitcoind_version)
VALUES (true, $1::text::timestamptz, $2::integer, $3::text, $4::text::timestamptz,
        $5::bigint, $6::bigint, clock_timestamp(), $7::text)
ON CONFLICT (id) DO UPDATE SET
  snapshot_taken_at = EXCLUDED.snapshot_taken_at,
  block_height      = EXCLUDED.block_height,
  block_hash        = EXCLUDED.block_hash,
  block_time        = EXCLUDED.block_time,
  utxo_count        = EXCLUDED.utxo_count,
  total_sats        = EXCLUDED.total_sats,
  load_finished_at  = EXCLUDED.load_finished_at,
  bitcoind_version  = EXCLUDED.bitcoind_version
