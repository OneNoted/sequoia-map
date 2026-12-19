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

#[tokio::test]
async fn managed_rollback_can_still_write_history_after_the_clock_upgrade()
-> Result<(), Box<dyn std::error::Error>> {
    use sqlx_core::migrate::Migrator;
    use sqlx_core::raw_sql::raw_sql;

    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return Ok(());
    };
    let pool = sqlx::PgPool::connect(&url).await?;
    let mut tx = pool.begin().await?;
    raw_sql("CREATE SCHEMA clock_upgrade; SET LOCAL search_path TO clock_upgrade")
        .execute(&mut *tx)
        .await?;
    let mut previous = Migrator::new(migrations_path()).await?;
    previous.migrations.to_mut().retain(|m| m.version <= 15);
    previous.set_ignore_missing(true).run(&mut *tx).await?;
    raw_sql(include_str!("../migrations/managed/guard.sql"))
        .execute(&mut *tx)
        .await?;
    Migrator::new(migrations_path().join("managed").as_path())
        .await?
        .set_ignore_missing(true)
        .run(&mut *tx)
        .await?;
    raw_sql("SELECT pg_advisory_xact_lock(1936548176);
             INSERT INTO map_writer(instance,backend) VALUES(current_setting('application_name'),pg_backend_pid())")
        .execute(&mut *tx).await?;
    Migrator::new(migrations_path())
        .await?
        .set_ignore_missing(true)
        .run(&mut *tx)
        .await?;
    raw_sql(include_str!("../migrations/managed/ticks.sql"))
        .execute(&mut *tx)
        .await?;
    previous.run(&mut *tx).await?;
    sqlx::query("UPDATE history_meta SET seq_reserved_through = 4097")
        .execute(&mut *tx)
        .await?;
    raw_sql("SET LOCAL application_name = 'paused'")
        .execute(&mut *tx)
        .await?;
    for statement in [
        "INSERT INTO history_resource_poll VALUES(now(), false, NULL)",
        "INSERT INTO resource_samples SELECT * FROM resource_samples WHERE false",
        "UPDATE history_resource_cursor SET through_seq = 1",
    ] {
        let mut attempt = sqlx_core::connection::Connection::begin(&mut *tx).await?;
        let err = sqlx::query(statement)
            .execute(&mut *attempt)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("inactive map writer"), "{err}");
        attempt.rollback().await?;
    }
    tx.rollback().await?;
    Ok(())
}
