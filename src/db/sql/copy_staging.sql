COPY utxoset_staging.utxos
     (value_sats, created_at, height, vout, coinbase, txid, script_pubkey)
     FROM STDIN WITH (FORMAT binary, FREEZE)
