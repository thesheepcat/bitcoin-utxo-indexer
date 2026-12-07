INSERT INTO utxoset.snapshot_info
  (id, snapshot_taken_at, block_height, block_hash, block_time,
   utxo_count, total_sats, load_finished_at, bitcoind_version)
VALUES (true, $1::timestamptz, $2::integer, $3::text, $4::timestamptz,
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
