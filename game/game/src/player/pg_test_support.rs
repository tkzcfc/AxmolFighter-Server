use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

pub(super) async fn with_schema(max_connections: u32, case: impl AsyncFnOnce(PgPool) + 'static) {
    static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);
    let url = std::env::var("AXMOL_TEST_DATABASE_URL").expect("set AXMOL_TEST_DATABASE_URL");
    assert!(!url.trim().is_empty());
    // Numeric components only. The sequence distinguishes concurrent tests within one clock tick.
    let schema = format!(
        "axmol_test_{:x}_{:x}_{:x}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed),
    );
    assert!(schema.len() <= 63);
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let search_path = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .after_connect(move |connection, _| {
            let sql = search_path.clone();
            Box::pin(async move {
                sqlx::query(&sql).execute(connection).await?;
                Ok(())
            })
        })
        .connect_lazy(&url)
        .unwrap();
    // A name collision must fail before we take responsibility for dropping the schema.
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let db = pool.clone();
    let result = tokio::task::LocalSet::new()
        .run_until(async move {
            tokio::task::spawn_local(async move {
                sqlx::migrate!("./migrations").run(&db).await.unwrap();
                case(db).await;
            })
            .await
        })
        .await;
    pool.close().await;
    let cleanup = sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await;
    admin.close().await;
    if let Err(error) = result {
        if let Err(failure) = cleanup {
            eprintln!("Failed to drop schema {schema}: {failure}");
        }
        match error.try_into_panic() {
            Ok(payload) => std::panic::resume_unwind(payload),
            Err(cancelled) => panic!("Database test task cancelled: {cancelled}"),
        }
    }
    cleanup.unwrap();
}
