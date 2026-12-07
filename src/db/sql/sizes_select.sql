-- Sizes of utxoset.utxos and each of its indexes (SPEC §8.1, `status`).
SELECT
  pg_relation_size('utxoset.utxos'::regclass)       AS table_bytes,
  pg_indexes_size('utxoset.utxos'::regclass)        AS indexes_bytes,
  pg_total_relation_size('utxoset.utxos'::regclass) AS total_bytes
