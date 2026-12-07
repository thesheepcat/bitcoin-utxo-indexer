//! PostgreSQL access: connections and the embedded SQL (SPEC §7, §8.3).

pub mod init;

use tokio_postgres::{Client, Config as PgConfig, NoTls};

use crate::config::Config;
use crate::err;
use crate::exit::{code, AppError, AppResult, Phase};

/// Embedded SQL, compiled into the binary.
pub mod sql {
    pub const INIT: &str = include_str!("sql/init.sql");
    pub const CREATE_STAGING: &str = include_str!("sql/create_staging.sql");
    pub const COPY_STAGING: &str = include_str!("sql/copy_staging.sql");
    pub const INDEX_CREATED_AT: &str = include_str!("sql/index_created_at.sql");
    pub const INDEX_SCRIPT_PUBKEY: &str = include_str!("sql/index_script_pubkey.sql");
    pub const ANALYZE_STAGING: &str = include_str!("sql/analyze_staging.sql");
    pub const DROP_STAGING: &str = include_str!("sql/drop_staging.sql");
    pub const SWAP_DDL: &str = include_str!("sql/swap_ddl.sql");
    pub const SNAPSHOT_INFO_UPSERT: &str = include_str!("sql/snapshot_info_upsert.sql");
    pub const CHECK_SCHEMA: &str = include_str!("sql/check_schema.sql");
    pub const SNAPSHOT_INFO_SELECT: &str = include_str!("sql/snapshot_info_select.sql");
    pub const SIZES_SELECT: &str = include_str!("sql/sizes_select.sql");
    pub const INDEX_SIZES_SELECT: &str = include_str!("sql/index_sizes_select.sql");
    pub const VERIFY_SAMPLE: &str = include_str!("sql/verify_sample.sql");
}

/// The lowest supported server version (SPEC §9 P1 check 7): PostgreSQL 18.
pub const MIN_SERVER_VERSION_NUM: i32 = 180_000;

/// A live connection. Dropping it closes the connection task.
pub struct Db {
    pub client: Client,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Db {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Build the connection parameters. No password is ever sent (SPEC §8.3):
/// `pg_hba.conf` decides who may connect.
fn pg_config(cfg: &Config, user: &str) -> PgConfig {
    let mut pg = PgConfig::new();
    if cfg.db_host_is_socket() {
        pg.host_path(&cfg.database.host);
    } else {
        pg.host(&cfg.database.host);
    }
    pg.port(cfg.database.port)
        .dbname(&cfg.database.dbname)
        .user(user)
        .application_name("utxoset-snapshot");
    pg
}

/// Describe the connection target for log and error messages.
pub fn target(cfg: &Config, user: &str) -> String {
    if cfg.db_host_is_socket() {
        format!(
            "{} (unix socket {}/.s.PGSQL.{}, user {})",
            cfg.database.dbname, cfg.database.host, cfg.database.port, user
        )
    } else {
        format!(
            "{} (tcp {}:{}, user {})",
            cfg.database.dbname, cfg.database.host, cfg.database.port, user
        )
    }
}

/// Connect as `user`, mapping every failure to exit code 26.
pub async fn connect(cfg: &Config, user: &str, phase: Phase) -> AppResult<Db> {
    let pg = pg_config(cfg, user);
    let (client, connection) = pg.connect(NoTls).await.map_err(|e| {
        err!(
            code::DATABASE,
            phase,
            "cannot connect to PostgreSQL {}: {}",
            target(cfg, user),
            e
        )
    })?;
    let task = tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::error!(phase = "db", error = %e, "PostgreSQL connection closed with an error");
        }
    });
    Ok(Db { client, task })
}

/// Turn a database error into an [`AppError`] with the given code.
pub fn db_err(code: i32, phase: Phase, what: &str, e: &tokio_postgres::Error) -> AppError {
    let mut message = format!("{}: {}", what, e);
    if let Some(dbe) = e.as_db_error() {
        message = format!(
            "{}: {} (SQLSTATE {}{}{})",
            what,
            dbe.message(),
            dbe.code().code(),
            dbe.detail()
                .map(|d| format!(", detail: {}", d))
                .unwrap_or_default(),
            dbe.hint()
                .map(|h| format!(", hint: {}", h))
                .unwrap_or_default(),
        );
    }
    AppError::new(code, phase, message)
}

/// Quote an identifier for use in SQL that cannot take a parameter.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// What the database looks like, as reported by `check_schema.sql`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaState {
    pub server_version_num: i32,
    pub has_schema_utxoset: bool,
    pub has_schema_staging: bool,
    pub has_snapshot_info: bool,
    pub has_staging_table: bool,
}

impl SchemaState {
    /// `true` when `init-db` has run successfully.
    pub fn initialised(&self) -> bool {
        self.has_schema_utxoset && self.has_schema_staging && self.has_snapshot_info
    }

    /// The objects `init-db` still has to create.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.has_schema_utxoset {
            out.push("schema utxoset");
        }
        if !self.has_schema_staging {
            out.push("schema utxoset_staging");
        }
        if !self.has_snapshot_info {
            out.push("table utxoset.snapshot_info");
        }
        out
    }
}

/// Run `check_schema.sql`.
pub async fn schema_state(db: &Db, phase: Phase) -> AppResult<SchemaState> {
    let row = db
        .client
        .query_one(sql::CHECK_SCHEMA, &[])
        .await
        .map_err(|e| {
            db_err(
                code::DATABASE,
                phase,
                "cannot inspect the database schema",
                &e,
            )
        })?;
    Ok(SchemaState {
        server_version_num: row.get("server_version_num"),
        has_schema_utxoset: row.get("has_schema_utxoset"),
        has_schema_staging: row.get("has_schema_staging"),
        has_snapshot_info: row.get("has_snapshot_info"),
        has_staging_table: row.get("has_staging_table"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_quoting() {
        assert_eq!(quote_ident("utxoset"), "\"utxoset\"");
        assert_eq!(quote_ident("we\"ird"), "\"we\"\"ird\"");
    }

    #[test]
    fn embedded_sql_is_present_and_shaped_as_expected() {
        assert!(sql::INIT.contains("CREATE ROLE utxoset_writer LOGIN"));
        assert!(sql::INIT.contains("{{DBNAME}}"));
        assert!(sql::INIT.contains("SET ROLE utxoset_writer"));
        assert!(sql::INIT.contains("RESET ROLE"));
        assert!(sql::INIT.contains("CREATE TABLE IF NOT EXISTS utxoset.snapshot_info"));
        assert!(
            !sql::INIT.contains("CREATE TYPE"),
            "the script_type ENUM is no longer created"
        );
        assert!(sql::INIT.contains("DROP TYPE IF EXISTS utxoset.script_type"));
        assert!(sql::CREATE_STAGING.contains("DROP TABLE IF EXISTS utxoset_staging.utxos"));
        assert!(sql::CREATE_STAGING.contains("CREATE TABLE utxoset_staging.utxos"));
        // No column of either name is defined any more (the file's header
        // comment still mentions them, so check the statement itself).
        let body = &sql::CREATE_STAGING[sql::CREATE_STAGING.find("CREATE TABLE").unwrap()..];
        assert!(!body.contains("address"), "{}", body);
        assert!(!body.contains("script_type"), "{}", body);
        assert!(sql::COPY_STAGING.contains("FORMAT binary, FREEZE"));
        assert!(sql::COPY_STAGING
            .contains("(value_sats, created_at, height, vout, coinbase, txid, script_pubkey)"));
        assert!(sql::INDEX_CREATED_AT.contains("utxos_created_at_idx"));
        assert!(sql::INDEX_SCRIPT_PUBKEY.contains("utxos_script_pubkey_idx"));
        assert!(sql::INDEX_SCRIPT_PUBKEY.contains("(script_pubkey)"));
        // A B-tree cannot hold the longest scriptPubKey the UTXO set
        // actually contains; the index type is load-bearing, not cosmetic.
        assert!(sql::INDEX_SCRIPT_PUBKEY.contains("USING hash"));
        assert!(sql::SWAP_DDL.contains("ALTER TABLE utxoset_staging.utxos SET SCHEMA utxoset"));
        assert!(sql::SWAP_DDL.contains("GRANT SELECT ON utxoset.utxos TO utxoset_reader"));
        assert!(sql::SNAPSHOT_INFO_UPSERT.contains("ON CONFLICT (id) DO UPDATE SET"));
        assert!(sql::SNAPSHOT_INFO_UPSERT.contains("clock_timestamp()"));
        // Both timestamps must be bound as text and cast server-side. A bare
        // `$n::timestamptz` makes the server type the parameter as timestamptz,
        // which tokio-postgres cannot serialize a `String` into: P7 then dies
        // with "error serializing parameter 0" before reaching the database.
        assert!(sql::SNAPSHOT_INFO_UPSERT.contains("$1::text::timestamptz"));
        assert!(sql::SNAPSHOT_INFO_UPSERT.contains("$4::text::timestamptz"));
        assert!(sql::VERIFY_SAMPLE.contains("TABLESAMPLE SYSTEM ({{PERCENT}})"));
        assert!(sql::VERIFY_SAMPLE.contains("LIMIT $1::bigint"));
    }

    #[test]
    fn column_order_matches_the_spec() {
        // Fixed-size columns first, variable-size ones last (SPEC §7.2).
        let s = sql::CREATE_STAGING;
        let order = [
            "value_sats",
            "created_at",
            "height",
            "vout",
            "coinbase",
            "txid",
            "script_pubkey",
        ];
        let mut last = 0usize;
        for col in order {
            let at = s.find(col).unwrap_or_else(|| panic!("{} missing", col));
            assert!(at > last, "column {} is out of order", col);
            last = at;
        }
    }

    #[test]
    fn schema_state_reporting() {
        let full = SchemaState {
            server_version_num: 180_001,
            has_schema_utxoset: true,
            has_schema_staging: true,
            has_snapshot_info: true,
            has_staging_table: false,
        };
        assert!(full.initialised());
        assert!(full.missing().is_empty());

        let empty = SchemaState {
            server_version_num: 180_001,
            has_schema_utxoset: false,
            has_schema_staging: false,
            has_snapshot_info: false,
            has_staging_table: false,
        };
        assert!(!empty.initialised());
        assert_eq!(empty.missing().len(), 3);
    }
}
