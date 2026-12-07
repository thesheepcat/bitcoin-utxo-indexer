SELECT c.relname AS index_name, pg_relation_size(c.oid) AS bytes
FROM pg_class c
JOIN pg_index i ON i.indexrelid = c.oid
JOIN pg_class t ON t.oid = i.indrelid
JOIN pg_namespace n ON n.oid = t.relnamespace
WHERE n.nspname = 'utxoset' AND t.relname = 'utxos'
ORDER BY c.relname
