-- P6 check 3 (SPEC §9): pick up to `verify_sample` random rows.
-- {{PERCENT}} is replaced by the computed TABLESAMPLE percentage
--   min(100, max(0.0001, 400 * verify_sample / loaded_rows))
-- as a plain decimal literal, because a sampling percentage is part of the
-- scan plan rather than a value; it is a program-computed float, never input.
SELECT txid, vout, value_sats, height, coinbase, script_pubkey
FROM utxoset_staging.utxos TABLESAMPLE SYSTEM ({{PERCENT}})
ORDER BY random() LIMIT $1::bigint
