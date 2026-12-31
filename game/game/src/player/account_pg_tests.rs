//! Synthetic PostgreSQL tests. No connection is attempted without controller attestation.
use std::{path::PathBuf, sync::Arc, time::Duration};

use backend_framework::{
    connection_identity::ConnectionIdentity, service_id::SERVICE_ID_GAME, session::BackendSession,
    session_delegate::SessionDelegate,
};
use protocol::{game::*, message_map::MessageType, types::*};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use super::{PlayerSessionDelegate, VerifiedLogin};
use crate::account::SelectedCharacter;
use crate::game_shared::{GameShared, SnapshotLoad};

pub(in crate::player) struct Fixture {
    admin: PgPool,
    pub(in crate::player) pool: PgPool,
    options: PgConnectOptions,
    schema: String,
    record: PathBuf,
    pub(in crate::player) account: i64,
    pub(in crate::player) character: i64,
    cleaned: bool,
}

impl Fixture {
    pub(in crate::player) async fn new() -> Self {
        let verified = crate::player::pg_test_support::verified_database().await;
        let admin = verified.admin;
        let options = verified.options;
        let schema = format!(
            "account_pg_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let record = verified.run_root.join(format!("{schema}.cleanup"));
        use std::io::Write;
        let mut ledger = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&record)
            .unwrap();
        writeln!(
            ledger,
            "database={}\nschema={}\nstate=creation_pending\nsystem_identifier={}",
            verified.db_name, schema, verified.pg_system_identifier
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
        fixture.character = sqlx::query_scalar("INSERT INTO characters (player_id, name, class_id, profession_id, level, hair_fashion_id, clothes_fashion_id, skin_fashion_id) VALUES ($1, 'SyntheticPG', 1, 12, 100, 101004, 101002, 101007) RETURNING id")
            .bind(fixture.account).fetch_one(&fixture.pool).await.unwrap();
        sqlx::query("INSERT INTO character_skill_slots (character_id,slot,leaf_id) VALUES ($1,1,0),($1,2,1200),($1,3,0)")
            .bind(fixture.character).execute(&fixture.pool).await.unwrap();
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

    pub(in crate::player) fn shared(&self) -> Arc<GameShared> {
        GameShared::new(
            self.pool.clone(),
            Arc::new(crate::tables::tests::sample_tables()),
            BackendSession::new(SERVICE_ID_GAME, 1),
        )
    }

    pub(in crate::player) async fn player(
        &self,
        sid: u32,
        shared: Arc<GameShared>,
    ) -> Arc<PlayerSessionDelegate> {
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
            .load_character_snapshot(self.account, self.character, SnapshotLoad::ReadOnly)
            .await
            .unwrap()
            .unwrap();
        assert!(p.shared.account.commit_selection_locked(sid, None, c));
        p
    }

    pub(in crate::player) async fn clean(mut self) {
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

fn weapon(character_id: i64, id: i32) -> WeaponSelectReq {
    WeaponSelectReq {
        character_id,
        profession_id: 12,
        current_weapon_id: Some(id),
    }
}
async fn consistent(p: &PlayerSessionDelegate) -> SelectedCharacter {
    let (identity, selected) = p.ready_selection().unwrap();
    let db = p
        .shared
        .load_character_snapshot(
            identity.player_id,
            identity.character_id,
            SnapshotLoad::ReadOnly,
        )
        .await
        .unwrap()
        .unwrap();
    let current = p
        .shared
        .account
        .character_for_session(p.session_id)
        .unwrap();
    assert!(Arc::ptr_eq(&selected, &current));
    let confirmed = SelectedCharacter::from_snapshot(db).unwrap();
    let character = &confirmed.character;
    assert_eq!(selected.inventory, confirmed.inventory);
    assert_eq!(selected.prologue, confirmed.prologue);
    assert_eq!(
        selected.character.current_weapon_id,
        character.current_weapon_id
    );
    assert_eq!(selected.character.pets, character.pets);
    assert_eq!(selected.character.story_seen, character.story_seen);
    assert_eq!(selected.character.active_pet_id, character.active_pet_id);
    confirmed
}

// Observe the actual SQL wait; scheduler yields and timeout are diagnostics, never ordering evidence.
pub(in crate::player) async fn blocked(f: &Fixture, blocker: i32, count: i64) {
    blocked_on(f, blocker, count, "%characters%").await;
}

pub(in crate::player) async fn blocked_on(f: &Fixture, blocker: i32, count: i64, pattern: &str) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)) AND application_name = $2 AND wait_event_type = 'Lock' AND query LIKE $3")
                .bind(blocker).bind(&f.schema).bind(pattern).fetch_one(&f.admin).await.unwrap();
            if n >= count { break; }
            tokio::task::yield_now().await;
        }
    }).await.expect("production SQL did not reach observed row lock wait");
}

#[tokio::test]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn progress_postgres_replacement_mixed_invalid_and_unowned() {
    let f = Fixture::new().await;
    sqlx::query("INSERT INTO character_pets (character_id,config_id,level,star) VALUES ($1,10,1,0),($1,20,1,0)")
        .bind(f.character).execute(&f.pool).await.unwrap();
    let p = f.player(42, f.shared()).await;
    let mut persisted = Vec::<FashionInfo>::new();
    let mut pets = p.shared.tables.initial_pets();
    for (id, pet_id) in [(11, 10), (12, 20)] {
        let pet = pets.iter_mut().find(|v| v.config_id == pet_id).unwrap();
        pet.level = 8;
        pet.star = 3;
        assert_eq!(
            p.handle_fashion_wear(FashionWearReq {
                character_id: f.character,
                outfit: Some(FashionOutfit {
                    choices: vec![FashionChoice {
                        position: 2,
                        config_id: Some(id),
                        instance_id: None,
                    }]
                })
            })
            .await
            .code,
            0
        );
        assert_eq!(
            p.handle_weapon_select(weapon(f.character, 3001)).await.code,
            0
        );
        let confirmation = p
            .handle_pet_sync(PetSyncReq {
                character_id: f.character,
                targets: vec![PetTarget {
                    config_id: pet_id,
                    level: Some(8),
                    star: Some(3),
                }],
                target_active_pet_id: Some(pet_id),
            })
            .await;
        assert_eq!(
            (confirmation.code, confirmation.commit_status()),
            (0, CommitStatus::Confirmed)
        );
        assert_eq!(confirmation.pets, [pet.clone()]);
        let db = consistent(&p).await;
        let fashion_ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM character_fashions WHERE character_id = $1 ORDER BY id",
        )
        .bind(f.character)
        .fetch_all(&f.pool)
        .await
        .unwrap();
        assert_eq!(fashion_ids.len(), persisted.len() + 1);
        let instance_id = *fashion_ids.last().unwrap();
        assert!(instance_id > 0);
        for item in &mut persisted {
            item.worn = false;
        }
        persisted.push(FashionInfo {
            id: instance_id,
            config_id: id,
            position: 2,
            worn: true,
        });
        assert_eq!(db.inventory.fashions, persisted);
        assert_eq!(db.character.pets, pets);
        assert_eq!(db.character.current_weapon_id, Some(3001));
        assert_eq!(db.character.active_pet_id, Some(pet_id));
    }
    let before = consistent(&p).await;
    // Record physical row versions too: equal resulting values alone cannot prove zero writes.
    let versions = row_versions(&f).await;
    assert_eq!(
        p.handle_fashion_wear(FashionWearReq {
            character_id: f.character,
            outfit: Some(FashionOutfit {
                choices: vec![
                    FashionChoice {
                        position: 4,
                        config_id: Some(13),
                        instance_id: None
                    },
                    FashionChoice::default(),
                ]
            }),
        })
        .await
        .code,
        3
    );
    assert_eq!(
        p.handle_weapon_select(weapon(f.character, i32::MAX))
            .await
            .code,
        3
    );
    assert_eq!(
        p.handle_pet_sync(PetSyncReq {
            character_id: f.character,
            targets: vec![
                PetTarget {
                    config_id: 20,
                    level: Some(1),
                    star: Some(0)
                },
                PetTarget {
                    config_id: 10,
                    level: Some(0),
                    star: Some(0)
                }
            ],
            target_active_pet_id: Some(20),
        })
        .await
        .code,
        3
    );
    assert_eq!(row_versions(&f).await, versions);
    assert_eq!(consistent(&p).await, before);
    let reset = p.handle_weapon_select(weapon(f.character, 0)).await;
    assert_eq!(
        (
            reset.code,
            reset.character_id,
            reset.profession_id,
            reset.current_weapon_id
        ),
        (0, f.character, 12, Some(0))
    );
    assert_eq!(consistent(&p).await.character.current_weapon_id, Some(0));
    *p.account_id.lock().unwrap() = Some(f.account + 100);
    p.shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .insert(f.account + 100, 42);
    let versions = row_versions(&f).await;
    assert_eq!(
        p.handle_weapon_select(weapon(f.character, 3001)).await.code,
        2
    );
    assert_eq!(row_versions(&f).await, versions);
    assert!(p.selected_character().is_none());
    *p.account_id.lock().unwrap() = Some(f.account);
    p.shared
        .account
        .account_sessions
        .lock()
        .unwrap()
        .remove(&(f.account + 100));
    consistent(&p).await;
    drop(p);
    f.clean().await;
}

async fn row_versions(f: &Fixture) -> Vec<(String, String)> {
    sqlx::query_as("SELECT 'characters', xmin::text || ':' || ctid::text FROM characters UNION ALL SELECT 'fashion', xmin::text || ':' || ctid::text FROM character_fashions UNION ALL SELECT 'pet', xmin::text || ':' || ctid::text FROM character_pets ORDER BY 1, 2")
        .fetch_all(&f.pool).await.unwrap()
}

async fn dispatch_read(p: &PlayerSessionDelegate, character_id: i64) -> ReadSelectedCharacterResp {
    let response = p
        .on_client_request(ReadSelectedCharacterReq { character_id }.into())
        .await
        .unwrap();
    let MessageType::GameReadSelectedCharacterResp(response) = response else {
        panic!("wrong read response")
    };
    response
}

async fn verify_sealed_read_after_sql_wait(f: &Fixture) {
    // 即便新选角选的是同一角色，它的封存也不能使旧请求返回 412。
    for (reselect, revoke, expected_code) in
        [(false, false, 412), (true, false, 409), (false, true, 401)]
    {
        let p = f.player(42, f.shared()).await;
        let (original, selected) = p.ready_selection().unwrap();
        let mut tx = f.pool.begin().await.unwrap();
        let pid: i32 =
            sqlx::query_scalar("SELECT pg_backend_pid() FROM characters WHERE id=$1 FOR UPDATE")
                .bind(f.character)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        let reader = p.clone();
        let pending =
            tokio::spawn(async move { dispatch_read(&reader, original.character_id).await });
        blocked(f, pid, 1).await;
        let account = &p.shared.account;
        if reselect {
            account.seed_selection_for_test(f.account, p.session_id, (*selected).clone());
        }
        let current = p.captured_selection().unwrap();
        assert_eq!(current != original, reselect);
        assert!(account.selections.lock().unwrap().require_reload(current));
        if revoke {
            p.revoke_identity();
        }
        tx.rollback().await.unwrap();
        let response = pending.await.unwrap();
        assert_eq!(response.code, expected_code);
        assert!(response.snapshot.is_none());
        if !revoke {
            assert_eq!(p.captured_selection(), Some(current));
            assert!(p.ready_selection().is_none());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn progress_postgres_weapon_rechecks_locked_profession() {
    let f = Fixture::new().await;
    verify_sealed_read_after_sql_wait(&f).await;
    let p = f.player(42, f.shared()).await;
    assert_eq!(consistent(&p).await.character.current_weapon_id, Some(0));
    let original = p.captured_selection().unwrap();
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
    let request = weapon(f.character, 3001);
    let writer = tokio::spawn(async move { a.handle_weapon_select(request).await });
    blocked(&f, pid, 1).await;
    assert_eq!(
        p.handle_profession_change(ProfessionChangeReq {
            character_id: f.character,
            expected_profession_id: 12,
            profession_id: 12
        })
        .await
        .code,
        409
    );
    assert!(!writer.is_finished());
    let version: String = sqlx::query_scalar(
        "UPDATE characters SET profession_id=1 WHERE id=$1 RETURNING xmin::text || ':' || ctid::text",
    )
        .bind(f.character)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let response = writer.await.unwrap();
    assert_eq!(
        (
            response.code,
            response.commit_status(),
            response.character_id,
            response.profession_id,
            response.current_weapon_id
        ),
        (412, CommitStatus::Rejected, 0, 0, None)
    );
    // 客户端丢失写回执时只能重读核对。重复读也不能解封旧装配或泄露其他角色状态。
    for (id, code) in [
        (f.character, 412),
        (f.character + 1, 409),
        (f.character, 412),
    ] {
        let read = dispatch_read(&p, id).await;
        assert_eq!(read.code, code);
        assert!(read.snapshot.is_none());
    }
    assert_eq!(p.captured_selection(), Some(original));
    assert!(p.ready_selection().is_none());
    assert!(
        p.shared
            .account
            .character_for_session(p.session_id)
            .is_none()
    );
    let saved: (i32, i32, String) = sqlx::query_as(
        "SELECT profession_id,current_weapon_id,xmin::text || ':' || ctid::text FROM characters WHERE id=$1",
    ).bind(f.character).fetch_one(&f.pool).await.unwrap();
    assert_eq!(saved, (1, 0, version));
    drop(p);
    f.clean().await;
}

async fn accepted_sql(disconnect: bool) {
    let f = Fixture::new().await;
    let shared = f.shared();
    let old = f.player(42, shared.clone()).await;
    let request = weapon(f.character, 3001);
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
            .on_client_request(MessageType::GameWeaponSelectReq(request))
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
                    attempt: next.shared.account.login_orders.begin("synthetic_pg"),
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
        MessageType::GameWeaponSelectResp(r) => {
            assert_eq!(
                (r.code, r.commit_status(), r.character_id),
                if disconnect {
                    (409, CommitStatus::CommittedNeedsReload, f.character)
                } else {
                    (0, CommitStatus::Confirmed, f.character)
                }
            )
        }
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
                let r = r.roster.unwrap();
                assert_eq!(r.player_id, f.account);
                assert_eq!(r.characters.len(), 1);
                assert_eq!(r.characters[0].character_id, f.character);
                assert_eq!(r.characters[0].current_weapon_id, Some(3001));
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
            .load_character_snapshot(f.account, f.character, SnapshotLoad::ReadOnly)
            .await
            .unwrap()
            .unwrap();
        let loaded = loaded.character.unwrap();
        assert_eq!(loaded.character_id, f.character);
        assert_eq!(loaded.current_weapon_id, Some(3001));
        drop(reader);
        fresh.close().await;
        // A stale dispatched write cannot reset the confirmed weapon.
        match old
            .on_client_request(MessageType::GameWeaponSelectReq(weapon(f.character, 0)))
            .await
            .unwrap()
        {
            MessageType::GameWeaponSelectResp(r) => assert_eq!(r.code, 401),
            _ => panic!("wrong stale response"),
        }
        assert!(replacement.selected_character().is_none());
        assert!(shared.account.character_for_session(99).is_none());
        check_registration_and_roster(&f, shared.clone()).await;
    } else {
        assert!(shared.account.session_for_player(f.account).is_none());
        assert!(old.selected_character().is_none());
    }
    assert!(shared.account.character_for_session(42).is_none());
    // Separate physical connection pool proves committed visibility, not a cached handler result.
    let fresh = f.new_pool().await;
    let id: i32 = sqlx::query_scalar("SELECT current_weapon_id FROM characters WHERE id=$1")
        .bind(f.character)
        .fetch_one(&fresh)
        .await
        .unwrap();
    assert_eq!(id, 3001);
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

/// 在同一个受隔离清单约束的库中走完整认证与账号下读写，不通过选角设置列表。
async fn check_registration_and_roster(f: &Fixture, shared: Arc<GameShared>) {
    let p = bare_player(125, shared);
    let registration = RegisterReq {
        account: "roster_fixture".into(),
        password: format!("synthetic-{}", f.account),
        nickname: String::new(),
    };
    let registered = p.handle_register(registration.clone()).await;
    assert_eq!(
        (registered.code, registered.commit_status),
        (0, CommitStatus::Confirmed as i32)
    );
    let account = registered.player_id;
    assert!(account > 0 && account != f.account);
    assert!(p.account_id().is_none());
    assert!(p.shared.account.session_for_player(account).is_none());
    let duplicate = p.handle_register(registration.clone()).await;
    assert_eq!(
        (duplicate.code, duplicate.commit_status, duplicate.player_id),
        (1, CommitStatus::Rejected as i32, 0)
    );
    let login = LoginReq {
        account: registration.account,
        password: registration.password,
    };
    let rejected = p
        .handle_login(LoginReq {
            password: "invalid".into(),
            ..login.clone()
        })
        .await;
    assert_eq!(
        (rejected.code, rejected.result),
        (1, LoginResult::CredentialsRejected as i32)
    );
    assert!(p.account_id().is_none());
    let logged_in = p.handle_login(login).await;
    assert_eq!(
        (logged_in.code, logged_in.result),
        (0, LoginResult::Authenticated as i32)
    );
    assert_eq!(logged_in.account_info.unwrap().player_id, account);
    assert_eq!(p.account_id(), Some(account));
    let read = async |p: &PlayerSessionDelegate| {
        let reply = p
            .on_client_request(MessageType::GameFetchCharacterListReq(
                FetchCharacterListReq {},
            ))
            .await
            .unwrap();
        let MessageType::GameFetchCharacterListResp(reply) = reply else {
            panic!("wrong roster response")
        };
        assert_eq!(reply.code, 0);
        let roster = reply.roster.unwrap();
        assert_eq!(roster.player_id, account);
        roster.characters
    };
    assert!(read(&p).await.is_empty());
    let create = async |p: &PlayerSessionDelegate, name: &str| {
        let reply = p
            .on_client_request(MessageType::GameCreateCharacterReq(CreateCharacterReq {
                name: name.to_owned(),
                class_id: 1,
                gender: 0,
                hair_id: 101004,
                clothes_id: 101002,
            }))
            .await
            .unwrap();
        let MessageType::GameCreateCharacterResp(reply) = reply else {
            panic!("wrong creation response")
        };
        reply
    };
    // 让装备写入在角色已插入后失败，证明回滚不留下任何半成品。
    sqlx::query(
        "ALTER TABLE equipments ADD CONSTRAINT reject_initial_slot CHECK (slot <> 4) NOT VALID",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let failed = create(&p, "RosterOne").await;
    assert_eq!(
        (failed.code, failed.commit_status, failed.player_id),
        (-1, CommitStatus::Rejected as i32, 0)
    );
    assert!(failed.summary.is_none());
    assert!(read(&p).await.is_empty());
    sqlx::query("ALTER TABLE equipments DROP CONSTRAINT reject_initial_slot")
        .execute(&f.pool)
        .await
        .unwrap();
    let first = create(&p, "RosterOne").await;
    assert_eq!(
        (first.code, first.commit_status, first.player_id),
        (0, CommitStatus::Confirmed as i32, account)
    );
    let mut summary = first.summary.unwrap();
    assert_eq!(summary.current_weapon_id, Some(0));
    assert_eq!(summary.default_skins.len(), 3);
    assert_eq!(read(&p).await, [summary.clone()]);
    let slots: Vec<(i32, i64)> = sqlx::query_as(
        "SELECT slot, config_id FROM equipments WHERE owner_character_id = $1 ORDER BY slot",
    )
    .bind(summary.character_id)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(slots, (0..6).map(|slot| (slot, 0)).collect::<Vec<_>>());
    let duplicate = create(&p, "RosterOne").await;
    assert_eq!(
        (duplicate.code, duplicate.commit_status, duplicate.player_id),
        (1, CommitStatus::Rejected as i32, 0)
    );
    assert!(duplicate.summary.is_none());
    // 未决创角由另一事务持有账号锁，列表必须等它结束，再从后续语句读取新角色。
    let mut tx = f.pool.begin().await.unwrap();
    let blocker = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id = $1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    let second_id = sqlx::query_scalar::<_, i64>("INSERT INTO characters (player_id, name, class_id, profession_id, hair_fashion_id, clothes_fashion_id, skin_fashion_id) VALUES ($1, 'RosterTwo', 1, 1, 101004, 101002, 101007) RETURNING id")
        .bind(account).fetch_one(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO character_fashions (character_id, position, config_id, worn) VALUES ($1, 2, 11, true), ($1, 2, 12, false)")
        .bind(summary.character_id).execute(&mut *tx).await.unwrap();
    let reader = p.clone();
    let pending = tokio::spawn(async move {
        reader
            .on_client_request(MessageType::GameFetchCharacterListReq(
                FetchCharacterListReq {},
            ))
            .await
            .unwrap()
    });
    blocked_on(f, blocker, 1, "%FROM accounts%FOR UPDATE%").await;
    assert!(!pending.is_finished());
    tx.commit().await.unwrap();
    let MessageType::GameFetchCharacterListResp(reply) = pending.await.unwrap() else {
        panic!("wrong roster response")
    };
    assert_eq!(reply.code, 0);
    let roster = reply.roster.unwrap();
    assert_eq!(roster.player_id, account);
    assert_eq!(roster.characters.len(), 2);
    summary.worn_fashions = vec![TownFashionItem {
        position: 2,
        config_id: 11,
    }];
    assert_eq!(roster.characters[0], summary);
    assert_eq!(roster.characters[1].character_id, second_id);
    assert!(p.selected_character().is_none());
    sqlx::query("UPDATE server_settings SET value_int=2 WHERE key='max_character_count'")
        .execute(&f.pool)
        .await
        .unwrap();
    let full = create(&p, "RosterThree").await;
    assert_eq!(
        (full.code, full.commit_status),
        (2, CommitStatus::Rejected as i32)
    );
    assert_eq!(read(&p).await, roster.characters);
    sqlx::query("UPDATE server_settings SET value_int=1 WHERE key='max_character_count'")
        .execute(&f.pool)
        .await
        .unwrap();
    let invalid = p
        .handle_fetch_character_list(FetchCharacterListReq {})
        .await;
    assert_eq!(invalid.code, -1);
    assert!(invalid.roster.is_none());
    p.on_stop().await;
}

async fn dispatch_pets(p: &PlayerSessionDelegate, req: PetSyncReq) -> PetSyncResp {
    let MessageType::GamePetSyncResp(response) = p.on_client_request(req.into()).await.unwrap()
    else {
        panic!("wrong pet response")
    };
    response
}

async fn dispatch_story(
    p: &PlayerSessionDelegate,
    character_id: i64,
    story_id: i64,
) -> StoryCompleteResp {
    let req = StoryCompleteReq {
        character_id,
        story_id,
    };
    let MessageType::GameStoryCompleteResp(response) =
        p.on_client_request(req.into()).await.unwrap()
    else {
        panic!("wrong story response")
    };
    assert_eq!(response.story_id, story_id);
    response
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn pets_postgres_partial_targets_and_ordered_read() {
    let f = Fixture::new().await;
    let id = f.character;
    // 缺少已知配置 20，旧配置 99 当前正在跟随，任何正常操作都不得创建或删除这两行。
    sqlx::query("INSERT INTO character_pets(character_id,config_id,level,star) VALUES ($1,10,3,7), ($1,99,111,80)")
        .bind(id).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE characters SET active_pet_id=99 WHERE id=$1")
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    let p = f.player(42, f.shared()).await;
    p.shared.domain.town.bind_town_session(42, 7);
    let (sender, mut town) = tokio::sync::mpsc::unbounded_channel();
    p.shared.session.set_gateway_tx(sender);
    let target = |config_id, level, star| PetTarget {
        config_id,
        level,
        star,
    };
    let request = |targets, target_active_pet_id| PetSyncReq {
        character_id: id,
        targets,
        target_active_pet_id,
    };
    let legacy_version = async || {
        sqlx::query_scalar::<_,String>("SELECT xmin::text || ':' || ctid::text FROM character_pets WHERE character_id=$1 AND config_id=99")
        .bind(id).fetch_one(&f.pool).await.unwrap()
    };
    let original_legacy = legacy_version().await;
    let versions = row_versions(&f).await;
    for req in [
        request(
            vec![target(10, Some(4), None), target(20, Some(2), None)],
            Some(10),
        ),
        request(vec![target(99, Some(5), None)], None),
        request(vec![target(10, Some(101), None)], Some(10)),
        request(vec![target(10, None, Some(26))], Some(0)),
        request(vec![], Some(20)),
        request(vec![], Some(99)),
    ] {
        let rejected = dispatch_pets(&p, req).await;
        assert_eq!(
            (
                rejected.code,
                rejected.commit_status(),
                rejected.character_id
            ),
            (3, CommitStatus::Rejected, 0)
        );
        assert!(rejected.active_pet_id.is_none() && rejected.pets.is_empty());
    }
    assert_eq!(row_versions(&f).await, versions);
    assert_eq!(consistent(&p).await.character.active_pet_id, Some(99));
    let level = dispatch_pets(&p, request(vec![target(10, Some(4), None)], None)).await;
    assert_eq!(
        (level.commit_status(), level.active_pet_id),
        (CommitStatus::Confirmed, Some(99))
    );
    assert_eq!(
        level.pets,
        [PetInfo {
            config_id: 10,
            level: 4,
            star: 7
        }]
    );
    assert!(town.try_recv().is_err());

    // 宠物目标已写入，随后改变跟随的父行更新失败。整笔不能产生部分确认。
    sqlx::query(
        "ALTER TABLE characters ADD CONSTRAINT reject_pet_change CHECK (active_pet_id <> 10)",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let edit = request(vec![target(10, None, Some(8))], Some(10));
    let before = row_versions(&f).await;
    let rejected = dispatch_pets(&p, edit.clone()).await;
    assert_eq!(
        (rejected.code, rejected.commit_status()),
        (-1, CommitStatus::Rejected)
    );
    assert_eq!(row_versions(&f).await, before);
    assert_eq!(consistent(&p).await.character.pets[0], level.pets[0]);
    assert!(town.try_recv().is_err());
    sqlx::query("ALTER TABLE characters DROP CONSTRAINT reject_pet_change")
        .execute(&f.pool)
        .await
        .unwrap();

    // 持锁事务先改等级。后续只改星级的请求必须合并锁释放后的新等级，读回不能抢先返回。
    let mut tx = f.pool.begin().await.unwrap();
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM characters WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    sqlx::query("UPDATE character_pets SET level=5 WHERE character_id=$1 AND config_id=10")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    let writer = p.clone();
    let pending = tokio::spawn(async move { dispatch_pets(&writer, edit).await });
    blocked(&f, pid, 1).await;
    let reader = p.clone();
    let read = tokio::spawn(async move {
        reader
            .on_client_request(ReadSelectedCharacterReq { character_id: id }.into())
            .await
            .unwrap()
    });
    p.shared
        .account
        .account_gate
        .wait_until_waiting(f.account, 1)
        .await;
    assert!(!pending.is_finished() && !read.is_finished());
    tx.commit().await.unwrap();
    let ack = pending.await.unwrap();
    assert_eq!(
        (
            ack.code,
            ack.commit_status(),
            ack.character_id,
            ack.active_pet_id
        ),
        (0, CommitStatus::Confirmed, id, Some(10))
    );
    assert_eq!(
        ack.pets,
        [PetInfo {
            config_id: 10,
            level: 5,
            star: 8
        }]
    );
    let MessageType::GameReadSelectedCharacterResp(response) = read.await.unwrap() else {
        panic!("wrong read response")
    };
    assert_eq!(
        response.snapshot.unwrap().character.unwrap(),
        consistent(&p).await.character
    );
    assert!(town.try_recv().is_ok());
    assert!(town.try_recv().is_err());
    let versions = row_versions(&f).await;
    let same = dispatch_pets(&p, request(vec![target(10, Some(5), Some(8))], Some(10))).await;
    assert_eq!(same, ack);
    assert_eq!(row_versions(&f).await, versions);
    assert!(town.try_recv().is_err());
    let cancel = dispatch_pets(&p, request(vec![], Some(0))).await;
    assert!(cancel.pets.is_empty());
    assert_eq!(
        (cancel.commit_status(), cancel.active_pet_id),
        (CommitStatus::Confirmed, Some(0))
    );
    assert!(town.try_recv().is_ok());
    assert!(town.try_recv().is_err());
    assert_eq!(legacy_version().await, original_legacy);
    let saved = consistent(&p).await;
    assert_eq!(
        saved.character.pets,
        [
            ack.pets[0].clone(),
            PetInfo {
                config_id: 99,
                level: 111,
                star: 80
            }
        ]
    );
    let fresh = f.player(43, f.shared()).await;
    assert_eq!(fresh.selected_character().unwrap().as_ref(), &saved);
    f.clean().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires dedicated attested PostgreSQL manifest; controller runs centrally"]
async fn story_postgres_idempotent_completion_and_recovery() {
    let f = Fixture::new().await;
    let id = f.character;
    let p = f.player(42, f.shared()).await;
    p.shared.domain.town.bind_town_session(42, 7);
    let (sender, mut town) = tokio::sync::mpsc::unbounded_channel();
    p.shared.session.set_gateway_tx(sender);
    let story = 10_001_010_101;
    for (character, episode, code) in [(id + 1, story, 2), (id, i64::MAX, 3)] {
        let rejected = dispatch_story(&p, character, episode).await;
        assert_eq!(
            (
                rejected.code,
                rejected.commit_status(),
                rejected.character_id
            ),
            (code, CommitStatus::Rejected, 0)
        );
    }
    assert!(consistent(&p).await.character.story_seen.is_empty());
    let ack = dispatch_story(&p, id, story).await;
    assert_eq!(
        (ack.code, ack.commit_status(), ack.character_id),
        (0, CommitStatus::Confirmed, id)
    );
    let versions = async || {
        sqlx::query_as::<_,(String,String,String)>(
        "SELECT c.updated_at::text, c.xmin::text, s.xmin::text FROM characters c JOIN character_story_seen s ON s.character_id=c.id WHERE c.id=$1")
        .bind(id).fetch_all(&f.pool).await.unwrap()
    };
    let inserted = versions().await;
    assert_eq!(inserted.len(), 1);
    assert_eq!(dispatch_story(&p, id, story).await, ack);
    assert_eq!(versions().await, inserted);
    assert_eq!(consistent(&p).await.character.story_seen, [story]);

    // 模拟缓存版本在 SQL 等待期间变化。提交完成后只允许重读，响应不能伪装成成功或拒绝。
    let mut tx = f.pool.begin().await.unwrap();
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM characters WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    let writer = p.clone();
    let pending = tokio::spawn(async move { dispatch_story(&writer, id, 1001).await });
    blocked(&f, pid, 1).await;
    let (identity, previous) = p.ready_selection().unwrap();
    assert!(p.confirm_selection(identity, &previous, |_| {}));
    tx.commit().await.unwrap();
    let committed = pending.await.unwrap();
    assert_eq!(
        (
            committed.code,
            committed.commit_status(),
            committed.character_id
        ),
        (409, CommitStatus::CommittedNeedsReload, id)
    );
    assert_eq!(consistent(&p).await.character.story_seen, [1001, story]);
    assert!(town.try_recv().is_err());

    // 模拟原事务尚未释放锁时丢失提交应答，核对必须等到锁释放。
    let permit = p.shared.account.account_gate.acquire(f.account).await;
    let (key, selected) = p.ready_selection().unwrap();
    let mut tx = p.begin_progress_write(key).await.unwrap();
    let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    crate::repository::story::complete(&mut tx, id, story)
        .await
        .unwrap();
    let reader = p.clone();
    let pending = tokio::spawn(async move {
        let _permit = permit;
        reader
            .finish_progress_write(
                key,
                &selected,
                Err(sqlx::Error::Protocol("lost commit acknowledgement".into())),
                |_| panic!("unconfirmed progress published"),
            )
            .await
    });
    blocked(&f, pid, 1).await;
    assert!(p.ready_selection().is_none());
    tx.commit().await.unwrap();
    assert_eq!(
        pending.await.unwrap().unwrap_err().status,
        CommitStatus::Unknown
    );
    let saved = consistent(&p).await;
    assert_eq!(saved.character.story_seen, [1001, story]);
    assert_eq!(
        f.player(44, f.shared())
            .await
            .selected_character()
            .unwrap()
            .as_ref(),
        &saved
    );
    assert!(town.try_recv().is_err());

    let other:i64=sqlx::query_scalar("INSERT INTO accounts (account,password_hash) VALUES ('progress_other','fixture_hash') RETURNING id").fetch_one(&f.pool).await.unwrap();
    sqlx::query("UPDATE characters SET player_id=$1 WHERE id=$2")
        .bind(other)
        .bind(id)
        .execute(&f.pool)
        .await
        .unwrap();
    let before = row_versions(&f).await;
    assert_eq!(dispatch_story(&p, id, story).await.code, 2);
    assert_eq!(
        dispatch_pets(
            &p,
            PetSyncReq {
                character_id: id,
                targets: vec![],
                target_active_pet_id: Some(0)
            }
        )
        .await
        .code,
        2
    );
    assert_eq!(row_versions(&f).await, before);
    f.clean().await;
}
