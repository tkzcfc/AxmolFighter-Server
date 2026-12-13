//! Synthetic PostgreSQL tests. No connection is attempted without controller attestation.
use std::{path::PathBuf, str::FromStr, sync::Arc, time::Duration};

use backend_framework::{
    connection_identity::ConnectionIdentity, service_id::SERVICE_ID_GAME, session::BackendSession,
    session_delegate::SessionDelegate,
};
use protocol::{game::*, message_map::MessageType, types::*};
use serde::Deserialize;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use super::{PlayerSessionDelegate, VerifiedLogin};
use crate::game_shared::GameShared;

#[derive(Deserialize)]
struct Manifest {
    task_root: PathBuf,
    run_root: PathBuf,
    run_id: String,
    port: u16,
    db_name: String,
    db_user: String,
    pg_system_identifier: String,
}

struct Fixture {
    admin: PgPool,
    pool: PgPool,
    options: PgConnectOptions,
    schema: String,
    record: PathBuf,
    account: i64,
    character: i64,
    cleaned: bool,
}

impl Fixture {
    async fn new() -> Self {
        let run_id = std::env::var("AXMOL_PRERELEASE_RUN").expect("set AXMOL_PRERELEASE_RUN");
        assert!(run_id.len() == 24 && run_id.bytes().all(|b| b.is_ascii_hexdigit()));
        let task_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(4)
            .unwrap()
            .to_path_buf();
        let run_root = task_root
            .join("isolation/prerelease-20261213")
            .join(&run_id);
        // Python is already required by the controller runner. Normalize JSON to TOML
        // without adding a production dependency solely for test attestation.
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                r#"
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
records = [json.loads(p.read_text()) for p in root.glob('manifest-*.json')]
m = max(records, key=lambda x: x['recorded_at'])
assert m['synthetic_only'] is True and m['database_verified'] is True
assert m['container_id'] and m['pg_system_identifier']
for k in ['task_root', 'run_root', 'run_id', 'db_name', 'db_user', 'pg_system_identifier']:
    print(k + ' = ' + json.dumps(str(m[k])))
print('port = ' + str(m['ports']['postgres']))
"#,
            )
            .arg(&run_root)
            .output()
            .expect("python3 controller manifest reader");
        assert!(
            output.status.success(),
            "latest controller manifest is not database-verified"
        );
        let m: Manifest = toml::from_str(std::str::from_utf8(&output.stdout).unwrap()).unwrap();
        assert_eq!(m.task_root, task_root);
        assert_eq!(m.run_root, run_root);
        assert_eq!(m.run_id, run_id);
        assert_eq!(m.db_name, format!("db_{run_id}"));
        assert_eq!(m.db_user, format!("u_{run_id}"));
        assert_eq!(m.port, 55432);
        let url = std::env::var("AXMOL_TEST_DATABASE_URL").expect("set AXMOL_TEST_DATABASE_URL");
        let options = PgConnectOptions::from_str(&url).expect("valid PostgreSQL URL");
        assert_eq!(options.get_host(), "127.0.0.1");
        assert_eq!(options.get_port(), m.port);
        assert_eq!(options.get_database(), Some(m.db_name.as_str()));
        assert_eq!(options.get_username(), m.db_user);
        assert!(
            options.get_socket().is_none(),
            "Unix sockets are not allowed"
        );
        assert!(
            options.get_options().is_none(),
            "URL SQL options are not allowed"
        );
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
        let schema = format!(
            "account_pg_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let record = m.run_root.join(format!("{schema}.cleanup"));
        use std::io::Write;
        let mut ledger = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&record)
            .unwrap();
        writeln!(
            ledger,
            "database={}\nschema={}\nstate=creation_pending\nsystem_identifier={}",
            m.db_name, schema, m.pg_system_identifier
        )
        .unwrap();
        ledger.sync_all().unwrap();
        // No IF NOT EXISTS: a collision never grants ownership of an existing schema.
        sqlx::query(&format!("CREATE SCHEMA {schema}"))
            .execute(&admin)
            .await
            .unwrap();
        let mut fixture = Self {
            admin,
            pool: PgPoolOptions::new().connect_lazy_with(options.clone()),
            options,
            schema,
            record,
            account: 0,
            character: 0,
            cleaned: false,
        };
        fixture.pool = fixture.new_pool().await;
        sqlx::migrate!("./migrations")
            .run(&fixture.pool)
            .await
            .unwrap();
        fixture.account = sqlx::query_scalar("INSERT INTO accounts (account, password_hash) VALUES ('synthetic_pg', 'not-a-real-credential') RETURNING id")
            .fetch_one(&fixture.pool).await.unwrap();
        fixture.character = sqlx::query_scalar("INSERT INTO characters (player_id, name, class_id, profession_id, level) VALUES ($1, 'SyntheticPG', 1, 12, 100) RETURNING id")
            .bind(fixture.account).fetch_one(&fixture.pool).await.unwrap();
        fixture
    }

    async fn new_pool(&self) -> PgPool {
        let path = format!("SET search_path TO {}", self.schema);
        PgPoolOptions::new()
            .max_connections(6)
            .after_connect(move |c, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(&path).execute(c).await?;
                    Ok(())
                })
            })
            .connect_with(self.options.clone().application_name(&self.schema))
            .await
            .unwrap()
    }

    fn shared(&self) -> Arc<GameShared> {
        GameShared::new(
            self.pool.clone(),
            Arc::new(crate::tables::tests::sample_tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        )
    }

    async fn player(&self, sid: u32, shared: Arc<GameShared>) -> Arc<PlayerSessionDelegate> {
        let p = bare_player(sid, shared);
        *p.account_id.lock().unwrap() = Some(self.account);
        p.shared
            .account
            .account_sessions
            .lock()
            .unwrap()
            .insert(self.account, sid);
        let c = p
            .shared
            .load_character_by_id(self.character)
            .await
            .unwrap()
            .unwrap();
        *p.selected_character.lock().unwrap() = Some(c.clone());
        p.shared.account.set_selected_character_for_session(sid, c);
        p
    }

    async fn clean(mut self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP SCHEMA {} CASCADE", self.schema))
            .execute(&self.admin)
            .await
            .unwrap();
        std::fs::write(
            &self.record,
            format!("schema={}\nstate=dropped\n", self.schema),
        )
        .unwrap();
        self.cleaned = true;
        self.admin.close().await;
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !self.cleaned {
            eprintln!(
                "Retained test schema {}; cleanup record: {}",
                self.schema,
                self.record.display()
            );
        }
    }
}

fn bare_player(sid: u32, shared: Arc<GameShared>) -> Arc<PlayerSessionDelegate> {
    let (identity, owner) = ConnectionIdentity::issue_owned(sid);
    let p = Arc::new(PlayerSessionDelegate::new(sid, shared, identity));
    p.bind_fixture_identity(owner);
    p
}

fn arm(id: i32) -> ArmamentInfo {
    ArmamentInfo {
        config_id: id,
        level: 7,
        star: 2,
        grade: 3,
        skin_id: 4,
        skill_id: 5,
    }
}
fn arms(ids: &[i32]) -> ArmamentSyncReq {
    ArmamentSyncReq {
        armaments: ids.iter().map(|&id| arm(id)).collect(),
        appearance_id: 91,
    }
}
fn slots(id: i32) -> ArtifactSlotSyncReq {
    ArtifactSlotSyncReq {
        slots: if id == 0 {
            vec![]
        } else {
            vec![ArtifactSlotInfo {
                slot: 1,
                armament_id: id,
                occupation: 3,
                star: 5,
            }]
        },
    }
}

async fn consistent(p: &PlayerSessionDelegate) -> CharacterInfo {
    let db = p
        .shared
        .load_character_by_id(p.selected_character().unwrap().character_id)
        .await
        .unwrap()
        .unwrap();
    for cache in [
        p.selected_character().unwrap(),
        p.shared
            .account
            .character_for_session(p.session_id)
            .unwrap(),
    ] {
        assert_eq!(cache.fashions, db.fashions);
        assert_eq!(cache.armaments, db.armaments);
        assert_eq!(cache.armament_appearance_id, db.armament_appearance_id);
        assert_eq!(cache.pets, db.pets);
        assert_eq!(cache.active_pet_id, db.active_pet_id);
        assert_eq!(cache.artifact_slots, db.artifact_slots);
    }
    db
}

// Observe the actual SQL wait; scheduler yields and timeout are diagnostics, never ordering evidence.
async fn blocked(f: &Fixture, blocker: i32, count: i64) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)) AND application_name = $2 AND wait_event_type = 'Lock' AND query LIKE '%characters%'")
                .bind(blocker).bind(&f.schema).fetch_one(&f.admin).await.unwrap();
            if n >= count { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("production SQL did not reach observed character lock wait");
}

#[tokio::test]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn progress_postgres_replacement_mixed_invalid_refs_and_unowned() {
    let f = Fixture::new().await;
    let p = f.player(42, f.shared()).await;
    for id in [11, 12] {
        let fashions = vec![FashionInfo {
            config_id: id,
            position: 2,
            worn: true,
            ..Default::default()
        }];
        let pets = vec![PetInfo {
            config_id: id,
            level: 8,
            star: 3,
        }];
        assert_eq!(
            p.handle_fashion_wear(FashionWearReq {
                fashions: fashions.clone()
            })
            .await
            .code,
            0
        );
        assert_eq!(p.handle_armament_sync(arms(&[id])).await.code, 0);
        assert_eq!(
            p.handle_pet_sync(PetSyncReq {
                pets: pets.clone(),
                active_pet_id: id
            })
            .await
            .code,
            0
        );
        let db = consistent(&p).await;
        let fashion_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM character_fashions WHERE character_id = $1 ORDER BY id",
        )
        .bind(f.character)
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(fashion_ids.len(), 1);
        assert!(fashion_ids[0] > 0);
        assert_eq!(
            db.fashions,
            vec![FashionInfo {
                id: fashion_ids[0],
                ..fashions[0].clone()
            }]
        );
        assert_ne!(
            db.fashions[0].id, fashions[0].id,
            "request id must not become the persisted instance id"
        );
        assert_eq!(db.armaments, vec![arm(id)]);
        assert_eq!(db.pets, pets);
        assert_eq!(db.armament_appearance_id, 91);
        assert_eq!(db.active_pet_id, id);
    }
    let before = consistent(&p).await;
    // Record physical row versions too: equal resulting values alone cannot prove zero writes.
    let versions = row_versions(&f).await;
    assert_eq!(
        p.handle_fashion_wear(FashionWearReq {
            fashions: vec![
                FashionInfo {
                    config_id: 20,
                    ..Default::default()
                },
                FashionInfo::default()
            ]
        })
        .await
        .code,
        3
    );
    let mut bad = arms(&[20, 21]);
    bad.armaments[1].level = 0;
    assert_eq!(p.handle_armament_sync(bad).await.code, 3);
    assert_eq!(
        p.handle_pet_sync(PetSyncReq {
            pets: vec![
                PetInfo {
                    config_id: 20,
                    level: 1,
                    star: 0
                },
                PetInfo {
                    config_id: 21,
                    level: 0,
                    star: 0
                }
            ],
            active_pet_id: 20
        })
        .await
        .code,
        3
    );
    assert_eq!(row_versions(&f).await, versions);
    assert_eq!(consistent(&p).await, before);
    assert_eq!(p.handle_artifact_slot_sync(slots(12)).await.code, 0);
    let before = consistent(&p).await;
    let versions = row_versions(&f).await;
    assert_eq!(p.handle_armament_sync(arms(&[])).await.code, 4);
    assert_eq!(row_versions(&f).await, versions);
    assert_eq!(consistent(&p).await, before);
    assert_eq!(p.handle_artifact_slot_sync(slots(0)).await.code, 0);
    assert_eq!(p.handle_armament_sync(arms(&[])).await.code, 0);
    assert!(consistent(&p).await.armaments.is_empty());
    *p.account_id.lock().unwrap() = Some(f.account + 100);
    p.shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(f.account + 100, 42);
    let versions = row_versions(&f).await;
    assert_eq!(p.handle_armament_sync(arms(&[99])).await.code, 2);
    assert_eq!(p.handle_artifact_slot_sync(slots(99)).await.code, 2);
    assert_eq!(row_versions(&f).await, versions);
    consistent(&p).await;
    drop(p);
    f.clean().await;
}

async fn row_versions(f: &Fixture) -> Vec<(String, String)> {
    sqlx::query_as("SELECT 'characters', xmin::text || ':' || ctid::text FROM characters UNION ALL SELECT 'fashion', xmin::text || ':' || ctid::text FROM character_fashions UNION ALL SELECT 'armament', xmin::text || ':' || ctid::text FROM character_armaments UNION ALL SELECT 'pet', xmin::text || ':' || ctid::text FROM character_pets UNION ALL SELECT 'artifact', xmin::text || ':' || ctid::text FROM character_artifact_slots ORDER BY 1, 2")
        .fetch_all(&f.pool).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn progress_postgres_armament_and_artifact_share_owned_character_lock() {
    let f = Fixture::new().await;
    let p = f.player(42, f.shared()).await;
    assert_eq!(p.handle_armament_sync(arms(&[31])).await.code, 0);
    let mut tx = f.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM characters WHERE id = $1 FOR UPDATE")
        .bind(f.character)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let a = p.clone();
    let arm = tokio::spawn(async move { a.handle_armament_sync(arms(&[31])).await });
    blocked(&f, pid, 1).await;
    let a = p.clone();
    let artifact = tokio::spawn(async move { a.handle_artifact_slot_sync(slots(31)).await });
    // Both production handlers bypass dispatch only here, to test DB exclusion independently of account gate.
    // PostgreSQL may queue the second waiter behind the first, so count all transitively blocked lock waiters.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND application_name = $1 AND wait_event_type = 'Lock' AND query LIKE '%SELECT id FROM characters WHERE id = $1 AND player_id = $2 FOR UPDATE%'")
                .bind(&f.schema).fetch_one(&f.admin).await.unwrap();
            if n >= 2 { break; }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    assert!(!arm.is_finished() && !artifact.is_finished());
    tx.commit().await.unwrap();
    assert_eq!(arm.await.unwrap().code, 0);
    assert_eq!(artifact.await.unwrap().code, 0);
    assert_eq!(consistent(&p).await.artifact_slots, slots(31).slots);
    drop(p);
    f.clean().await;
}

async fn accepted_sql(disconnect: bool) {
    let f = Fixture::new().await;
    let shared = f.shared();
    let old = f.player(42, shared.clone()).await;
    assert_eq!(old.handle_armament_sync(arms(&[41])).await.code, 0);
    let mut tx = f.pool.begin().await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM characters WHERE id = $1 FOR UPDATE")
        .bind(f.character)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let writer = old.clone();
    let write = tokio::spawn(async move {
        writer
            .on_client_request(MessageType::GameArmamentSyncReq(arms(&[42])))
            .await
            .unwrap()
    });
    blocked(&f, pid, 1).await;
    let replacement = bare_player(99, shared.clone());
    let login = if disconnect {
        old.revoke_identity();
        old.on_stop().await;
        assert_eq!(shared.account.session_for_player(f.account), Some(42));
        None
    } else {
        let next = replacement.clone();
        let account = f.account;
        let mut login = tokio::spawn(async move {
            next.complete_authenticated_login(
                VerifiedLogin {
                    player_id: account,
                    nickname: "Synthetic".into(),
                    account: "synthetic_pg".into(),
                },
                4,
            )
            .await
        });
        tokio::select! {
            _ = shared.account.account_gate.wait_until_n_waiting(f.account, 1) => {},
            result = &mut login => panic!("replacement overtook SQL commit: {}", result.unwrap().code),
        }
        assert_eq!(shared.account.session_for_player(f.account), Some(42));
        Some(login)
    };
    assert!(!write.is_finished());
    tx.commit().await.unwrap();
    match write.await.unwrap() {
        MessageType::GameArmamentSyncResp(r) => assert_eq!(r.code, 0),
        _ => panic!("wrong write response"),
    }
    if let Some(login) = login {
        assert_eq!(login.await.unwrap().code, 0);
        assert_eq!(shared.account.session_for_player(f.account), Some(99));
        match replacement
            .on_client_request(MessageType::GameFetchCharacterListReq(
                FetchCharacterListReq::default(),
            ))
            .await
            .unwrap()
        {
            MessageType::GameFetchCharacterListResp(r) => {
                assert_eq!(r.code, 0);
                assert_eq!(r.characters.len(), 1);
                assert_eq!(r.characters[0].character_id, f.character);
                // List intentionally omits heavy progression; selection's loader reads it.
                assert!(r.characters[0].armaments.is_empty());
            }
            _ => panic!("wrong read response"),
        }
        let fresh = f.new_pool().await;
        let reader = GameShared::new(
            fresh.clone(),
            shared.tables.clone(),
            BackendSession::new(SERVICE_ID_GAME, 1),
        );
        let loaded = reader
            .load_character_by_id(f.character)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.character_id, f.character);
        assert_eq!(loaded.armaments, vec![arm(42)]);
        assert_eq!(loaded.armament_appearance_id, 91);
        assert!(loaded.artifact_slots.is_empty());
        drop(reader);
        fresh.close().await;
        // A stale dispatched write cannot reintroduce the previous inventory.
        match old
            .on_client_request(MessageType::GameArmamentSyncReq(arms(&[41])))
            .await
            .unwrap()
        {
            MessageType::GameArmamentSyncResp(r) => assert_eq!(r.code, 401),
            _ => panic!("wrong stale response"),
        }
        assert!(replacement.selected_character().is_none());
        assert!(shared.account.character_for_session(99).is_none());
    } else {
        assert!(shared.account.session_for_player(f.account).is_none());
        assert!(old.selected_character().is_none());
    }
    assert!(shared.account.character_for_session(42).is_none());
    // Separate physical connection pool proves committed visibility, not a cached handler result.
    let fresh = f.new_pool().await;
    let ids: Vec<i32> =
        sqlx::query_scalar("SELECT config_id FROM character_armaments WHERE character_id = $1")
            .bind(f.character)
            .fetch_all(&fresh)
            .await
            .unwrap();
    assert_eq!(ids, vec![42]);
    fresh.close().await;
    assert_eq!(shared.account.account_gate.waiting_count(f.account), 0);
    assert!(!shared.account.account_gate.has_slot(f.account));
    drop(old);
    drop(replacement);
    drop(shared);
    f.clean().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn account_postgres_accepted_sql_commit_precedes_verified_replacement_and_read() {
    accepted_sql(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn account_postgres_offline_accepted_sql_commits_and_cleans_original_state() {
    accepted_sql(true).await;
}
