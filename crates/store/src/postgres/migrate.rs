use anyhow::Context;
use sqlx::{Connection, PgConnection};

/// In the order they are applied; the names are recorded in the database.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init.sql", include_str!("../../migrations/0001_init.sql")),
    ("0002_custom_kinds.sql", include_str!("../../migrations/0002_custom_kinds.sql")),
    ("0003_access_grants.sql", include_str!("../../migrations/0003_access_grants.sql")),
];

/// Applies the migrations not applied yet in one transaction. The advisory lock
/// makes replicas starting together wait for each other instead of racing. Not
/// sqlx's migrator, whose bookkeeping differs from that of existing databases.
pub(super) async fn run(conn: &mut PgConnection) -> anyhow::Result<()> {
    let mut tx = conn.begin().await?;
    sqlx::raw_sql(
        "SELECT pg_advisory_xact_lock(hashtext('atellar_migrate'));
        CREATE TABLE IF NOT EXISTS schema_migrations (name text PRIMARY KEY)",
    )
    .execute(&mut *tx)
    .await?;
    let applied: Vec<String> = sqlx::query_scalar("SELECT name FROM schema_migrations").fetch_all(&mut *tx).await?;
    for &(name, sql) in MIGRATIONS {
        if applied.iter().any(|a| a == name) {
            continue;
        }
        sqlx::raw_sql(sql).execute(&mut *tx).await.context(name)?;
        sqlx::query("INSERT INTO schema_migrations (name) VALUES ($1)").bind(name).execute(&mut *tx).await?;
    }
    Ok(tx.commit().await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_file_is_listed_in_order() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|f| f.unwrap().file_name()).collect();
        files.sort();
        assert_eq!(files, MIGRATIONS.iter().map(|m| m.0).collect::<Vec<_>>());
    }
}
