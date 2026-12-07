SELECT
  to_char(snapshot_taken_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS') || 'Z'
    AS snapshot_taken_at,
  block_height,
  block_hash,
  to_char(block_time AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS') || 'Z'
    AS block_time,
  utxo_count,
  total_sats,
  to_char(load_finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS') || 'Z'
    AS load_finished_at,
  bitcoind_version
FROM utxoset.snapshot_info
