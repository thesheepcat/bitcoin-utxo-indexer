-- P7, inside the swap transaction (SPEC §9 P7).
DROP TABLE IF EXISTS utxoset.utxos;                    -- the previous snapshot and its indexes
ALTER TABLE utxoset_staging.utxos SET SCHEMA utxoset;  -- its indexes move with it
GRANT SELECT ON utxoset.utxos TO utxoset_reader;
