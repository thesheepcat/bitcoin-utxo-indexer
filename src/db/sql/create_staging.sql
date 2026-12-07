-- The UTXO table, created on every run in the private staging schema
-- (SPEC §7.2, without the `script_type` and `address` columns). Fixed-size
-- columns first, variable-size last, to avoid alignment padding in every row.
-- Keep this order.
DROP TABLE IF EXISTS utxoset_staging.utxos;

CREATE TABLE utxoset_staging.utxos (
  value_sats     bigint       NOT NULL,  -- amount in satoshis
  created_at     timestamptz  NOT NULL,  -- header time of the block at `height`
  height         integer      NOT NULL,  -- block height where the UTXO was created
  vout           integer      NOT NULL,  -- output index
  coinbase       boolean      NOT NULL,  -- true if created by a coinbase transaction
  txid           bytea        NOT NULL,  -- 32 bytes, explorer (display) byte order
  script_pubkey  bytea        NOT NULL   -- full, decompressed scriptPubKey
);
