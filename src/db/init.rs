//! The `init-db` command (SPEC §7.1, §8.1).

use crate::config::Config;
use crate::db::{self, sql};
use crate::err;
use crate::exit::{code, AppResult, Phase};

/// Create the roles, schemas and `snapshot_info` table.
///
/// Connects as `database.admin_user` through `database.host` with no password
/// and runs the embedded SQL as one implicit transaction. Idempotent.
pub async fn run(cfg: &Config) -> AppResult<()> {
    let user = cfg.database.admin_user.clone();
    tracing::info!(
        phase = "P1",
        target = %db::target(cfg, &user),
        "init-db: connecting"
    );
    let dbhandle = db::connect(cfg, &user, Phase::P1).await?;

    let statements = sql::INIT.replace("{{DBNAME}}", &db::quote_ident(&cfg.database.dbname));
    tracing::info!(
        phase = "P1",
        "init-db: creating roles, schemas and snapshot_info"
    );
    dbhandle
        .client
        .batch_execute(&statements)
        .await
        .map_err(|e| db::db_err(code::DATABASE, Phase::P1, "init-db failed", &e))?;

    let state = db::schema_state(&dbhandle, Phase::P1).await?;
    if !state.initialised() {
        return Err(err!(
            code::DATABASE,
            Phase::P1,
            "init-db finished but the database is still missing: {}",
            state.missing().join(", ")
        ));
    }
    if state.server_version_num < db::MIN_SERVER_VERSION_NUM {
        tracing::warn!(
            phase = "P1",
            server_version_num = state.server_version_num,
            "the server is older than PostgreSQL 18; `run` will refuse to start"
        );
    }
    tracing::info!(
        phase = "P1",
        server_version_num = state.server_version_num,
        "init-db: done"
    );
    Ok(())
}
