-- Objects created once by `utxoset-snapshot init-db` (SPEC §7.1,
-- without the `utxoset.script_type` ENUM).
-- Idempotent: it can be run again safely.
-- {{DBNAME}} is replaced by the quoted `database.dbname` from the config.

-- Roles
DO $$ BEGIN
  IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'utxoset_writer') THEN
    CREATE ROLE utxoset_writer LOGIN;
  END IF;
  IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'utxoset_reader') THEN
    CREATE ROLE utxoset_reader LOGIN;
  END IF;
END $$;

-- No passwords: pg_hba.conf (§6.3) decides who may connect
ALTER ROLE utxoset_writer PASSWORD NULL;
ALTER ROLE utxoset_reader PASSWORD NULL;

-- Limits for external clients
ALTER ROLE utxoset_reader CONNECTION LIMIT 20;
ALTER ROLE utxoset_reader SET statement_timeout = '10min';
ALTER ROLE utxoset_reader SET default_transaction_read_only = on;

-- Database and public-schema access
REVOKE ALL ON DATABASE {{DBNAME}} FROM PUBLIC;
GRANT CONNECT ON DATABASE {{DBNAME}} TO utxoset_writer, utxoset_reader;
REVOKE ALL ON SCHEMA public FROM PUBLIC;

-- Schemas (owned by the writer)
CREATE SCHEMA IF NOT EXISTS utxoset         AUTHORIZATION utxoset_writer;
CREATE SCHEMA IF NOT EXISTS utxoset_staging AUTHORIZATION utxoset_writer;
REVOKE ALL ON SCHEMA utxoset_staging FROM PUBLIC;
GRANT USAGE ON SCHEMA utxoset TO utxoset_reader;

-- Objects owned by the writer
SET ROLE utxoset_writer;

-- The snapshot no longer stores a script type, so the ENUM is not created.
-- An installation that ran an earlier version still has it; drop it once the
-- last table using it is gone. The handler keeps this idempotent and safe to
-- run while the previous snapshot is still live.
DO $$ BEGIN
  DROP TYPE IF EXISTS utxoset.script_type;
EXCEPTION WHEN dependent_objects_still_exist THEN NULL;
END $$;

CREATE TABLE IF NOT EXISTS utxoset.snapshot_info (
  id                boolean      PRIMARY KEY DEFAULT true CHECK (id),  -- allows only one row
  snapshot_taken_at timestamptz  NOT NULL,   -- UTC time just before dumptxoutset was called
  block_height      integer      NOT NULL,   -- base_height of the dump
  block_hash        text         NOT NULL,   -- base_hash, 64 hex chars, explorer byte order
  block_time        timestamptz  NOT NULL,   -- header timestamp of that block
  utxo_count        bigint       NOT NULL,
  total_sats        bigint       NOT NULL,
  load_finished_at  timestamptz  NOT NULL,   -- when the new data became live (swap commit)
  bitcoind_version  text         NOT NULL    -- getnetworkinfo.subversion, e.g. "/Satoshi:32.1.0/"
);
GRANT SELECT ON utxoset.snapshot_info TO utxoset_reader;

RESET ROLE;
