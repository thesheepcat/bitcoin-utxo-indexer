-- P1 check 7 (SPEC §9): is the database initialised?
SELECT
  current_setting('server_version_num')::int AS server_version_num,
  EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'utxoset')
    AS has_schema_utxoset,
  EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'utxoset_staging')
    AS has_schema_staging,
  EXISTS (SELECT 1 FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'utxoset' AND c.relname = 'snapshot_info'
            AND c.relkind = 'r')
    AS has_snapshot_info,
  EXISTS (SELECT 1 FROM pg_class c
          JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE n.nspname = 'utxoset_staging' AND c.relname = 'utxos'
            AND c.relkind = 'r')
    AS has_staging_table
