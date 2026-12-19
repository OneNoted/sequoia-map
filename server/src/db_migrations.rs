use std::path::Path;

const WORKSPACE_MIGRATIONS_DIR: &str = "server/migrations";
const CRATE_MIGRATIONS_DIR: &str = "./migrations";

fn migrations_path() -> &'static Path {
    let workspace_path = Path::new(WORKSPACE_MIGRATIONS_DIR);
    if workspace_path.exists() {
        return workspace_path;
    }
    Path::new(CRATE_MIGRATIONS_DIR)
}

pub async fn run(pool: &sqlx::PgPool) -> Result<(), sqlx_core::migrate::MigrateError> {
    let mut migrator = sqlx_core::migrate::Migrator::new(migrations_path()).await?;
    let managed = std::env::var_os("MAP_INSTANCE").is_some();
    migrator.set_ignore_missing(managed);
    migrator.run(pool).await?;
    if managed {
        if !crate::query_scalar::<_, bool>("SELECT to_regclass('map_writer') IS NOT NULL")
            .fetch_one(pool)
            .await?
        {
            sqlx_core::raw_sql::raw_sql(include_str!("../migrations/managed/guard.sql"))
                .execute(pool)
                .await?;
        }
        sqlx_core::raw_sql::raw_sql(include_str!("../migrations/managed/ticks.sql"))
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub async fn writer_mode(pool: &sqlx::PgPool, managed: bool) -> std::io::Result<()> {
    let path = migrations_path().join("managed");
    let mut migrator = sqlx_core::migrate::Migrator::new(path.as_path())
        .await
        .map_err(std::io::Error::other)?;
    migrator.set_ignore_missing(true);
    if managed {
        migrator.run(pool).await
    } else {
        migrator.undo(pool, 0).await
    }
    .map_err(std::io::Error::other)
}
