//! PostgreSQL fixtures share the same controller identity checks before any schema changes.
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::types::JsonValue;

#[derive(Deserialize)]
struct Manifest {
    task_root: PathBuf,
    run_root: PathBuf,
    run_id: String,
    synthetic_only: bool,
    database_verified: bool,
    container_id: String,
    ports: Ports,
    db_name: String,
    db_user: String,
    pg_system_identifier: String,
}

#[derive(Deserialize)]
struct Ports {
    postgres: u16,
}

fn check_task_root(task_root: &Path) {
    assert!(task_root.is_absolute() && task_root.is_dir());
    assert_eq!(task_root.canonicalize().unwrap(), task_root);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        let alice = Path::new("/Volumes/Alice");
        let device = alice.metadata().expect("mount /Volumes/Alice").dev();
        assert_ne!(device, alice.parent().unwrap().metadata().unwrap().dev());
        let parent = alice.join("CodexTmp");
        assert!(task_root != parent && task_root.starts_with(parent));
        assert_eq!(task_root.metadata().unwrap().dev(), device);
    }
}

impl Manifest {
    fn read(task_root: &Path, run_id: &str) -> Self {
        check_task_root(task_root);
        assert!(run_id.len() == 24 && run_id.bytes().all(|b| b.is_ascii_hexdigit()));
        let run_root = task_root.join("pg-tests").join(run_id);
        let path = run_root.join("manifest-verified.json");
        assert_eq!(
            path.canonicalize().unwrap(),
            path,
            "unexpected manifest path"
        );
        let json = std::fs::read_to_string(path)
            .unwrap()
            .parse::<JsonValue>()
            .expect("invalid manifest JSON");
        let m = Self::deserialize(json).expect("invalid PostgreSQL manifest");
        assert!(m.synthetic_only && m.database_verified);
        assert!(
            m.container_id.len() == 64 && m.container_id.bytes().all(|b| b.is_ascii_hexdigit())
        );
        assert_eq!(m.task_root, task_root);
        assert_eq!(m.run_root, run_root);
        assert_eq!(m.run_id, run_id);
        assert_eq!(m.ports.postgres, 55432);
        assert_eq!(m.db_name, format!("db_{run_id}"));
        assert_eq!(m.db_user, format!("u_{run_id}"));
        assert!(m.pg_system_identifier.parse::<u64>().is_ok_and(|id| id > 0));
        m
    }

    fn options(&self, url: &str) -> PgConnectOptions {
        let options = PgConnectOptions::from_str(url).expect("valid PostgreSQL URL");
        assert_eq!(options.get_host(), "127.0.0.1");
        assert_eq!(options.get_port(), self.ports.postgres);
        assert_eq!(options.get_database(), Some(self.db_name.as_str()));
        assert_eq!(options.get_username(), self.db_user);
        assert!(
            options.get_socket().is_none(),
            "Unix sockets are not allowed"
        );
        assert!(
            options.get_options().is_none(),
            "URL SQL options are not allowed"
        );
        options
    }
}

pub(super) struct VerifiedDatabase {
    pub(super) admin: PgPool,
    pub(super) options: PgConnectOptions,
    pub(super) run_root: PathBuf,
    pub(super) db_name: String,
    pub(super) pg_system_identifier: String,
}

pub(super) async fn verified_database() -> VerifiedDatabase {
    let task = std::env::var_os("AXMOL_TEST_TASK_ROOT").expect("set AXMOL_TEST_TASK_ROOT");
    let run_id = std::env::var("AXMOL_PRERELEASE_RUN").expect("set AXMOL_PRERELEASE_RUN");
    let m = Manifest::read(Path::new(&task), &run_id);
    let url = std::env::var("AXMOL_TEST_DATABASE_URL").expect("set AXMOL_TEST_DATABASE_URL");
    let options = m.options(&url);
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .unwrap();
    let identity: (String, String, String) = sqlx::query_as(
        "SELECT current_database(), current_user::text, system_identifier::text FROM pg_control_system()")
        .fetch_one(&admin).await.unwrap();
    assert_eq!(identity.0, m.db_name);
    assert_eq!(identity.1, m.db_user);
    assert_eq!(identity.2, m.pg_system_identifier);
    VerifiedDatabase {
        admin,
        options,
        run_root: m.run_root,
        db_name: m.db_name,
        pg_system_identifier: m.pg_system_identifier,
    }
}

pub(super) async fn with_schema(max_connections: u32, case: impl AsyncFnOnce(PgPool) + 'static) {
    static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);
    let verified = verified_database().await;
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
        .connect_lazy_with(verified.options);
    // A name collision must fail before we take responsibility for dropping the schema.
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&verified.admin)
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
        .execute(&verified.admin)
        .await;
    verified.admin.close().await;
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
