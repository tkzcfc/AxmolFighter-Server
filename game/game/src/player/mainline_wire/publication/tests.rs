use super::*;
use backend_framework::session_delegate::SessionDelegate;
use protocol::message_map::MessageType;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Copy)]
enum HistoryStatus { Confirmed, Pending, Unavailable }

// Only the evidence inputs are controlled here. The real account gate,
// selection, recovery path and wire responses run on the session delegate.
struct Readback {
    visible: Mutex<Option<StoredReceipt>>,
    proof: Mutex<Option<Original>>,
    absent: Mutex<AbsentProof>,
    current: Mutex<Option<CharacterSnapshot>>,
    snapshot: CharacterSnapshot,
    history: Mutex<HistoryStatus>,
    reads: AtomicUsize,
    history_reads: AtomicUsize,
    refreshes: AtomicUsize,
}

#[async_trait::async_trait]
impl Authority for Readback {
    async fn visible(&self, _: &PgPool, _: SelectionRef, operation: OperationId, version: RuleVersion)
        -> Result<Option<StoredReceipt>>
    {
        Ok(self.visible.lock().unwrap().filter(|row| {
            row.request.operation == operation && row.request.version == version
        }))
    }

    async fn durable_original(&self, player: i64, character: CharacterId, operation: OperationId,
        version: RuleVersion) -> Result<Option<Original>>
    {
        assert_eq!((player, character, operation.0.get(), version.0.get()), (100, CharacterId(11), 71, 9));
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(*self.proof.lock().unwrap())
    }

    async fn absent_proof(&self, key: OriginalKey) -> Result<AbsentProof> {
        assert_eq!((key.player_id, key.character, key.operation.0.get(), key.version.0.get()),
            (100, CharacterId(11), 71, 9));
        Ok(*self.absent.lock().unwrap())
    }

    async fn verified_snapshot(&self, player: i64, character: CharacterId, recovering: Option<Original>)
        -> Result<Option<CharacterSnapshot>>
    {
        if let Some(original) = recovering {
            assert_eq!(Some(original), *self.proof.lock().unwrap());
        }
        self.refreshes.fetch_add(1, Ordering::SeqCst);
        if (player, character) != (100, CharacterId(11)) { anyhow::bail!("unverified character") }
        match *self.history.lock().unwrap() {
            HistoryStatus::Confirmed => Ok(Some(self.current.lock().unwrap().clone()
                .unwrap_or_else(|| self.snapshot.clone()))),
            HistoryStatus::Pending => Ok(None),
            HistoryStatus::Unavailable => anyhow::bail!("unavailable durable history"),
        }
    }

    async fn verify_view(&self, _: &mut sqlx::PgConnection, _: SelectionRef,
        _: &MainlineState, _: NonZeroU32, _: &HashSet<PersonalClear>) -> Result<()>
    { panic!("original-key read must not evaluate current rules") }

    fn history(&self) -> Option<&dyn store::phase_one::Publication> {
        self.history_reads.fetch_add(1, Ordering::SeqCst);
        None
    }

    fn writes(&self) -> Option<&dyn store::phase_one::Publication> {
        panic!("original-key recovery must not request write admission or a curve")
    }

    async fn authorize_commit(&self, _: &mut sqlx::PgConnection, _: Original) -> Result<()> {
        panic!("recovery must not write")
    }
}

fn write() -> pb::MainlineWriteReq {
    pb::MainlineWriteReq {
        character_id: 11, operation_id: 71, rule_version: 9,
        action: Some(pb::mainline_write_req::Action::ClearTracking(pb::MainlineEmpty {})),
    }
}

async fn fixture(outcome: Outcome) -> (PlayerSessionDelegate, Arc<Readback>, Pending) {
    let delegate = crate::player::progress::tests::delegate().await;
    install_readback(delegate, outcome)
}

fn install_readback(delegate: PlayerSessionDelegate, outcome: Outcome) -> (PlayerSessionDelegate, Arc<Readback>, Pending) {
    let (owner, selected) = delegate.ready_selection().unwrap();
    let receipt = StoredReceipt { request: decode_write(write()).unwrap(), outcome };
    let mut snapshot = selected.as_ref().clone().into_snapshot(owner.player_id);
    snapshot.character.as_mut().unwrap().level = 4;
    let authority = Arc::new(Readback {
        absent: Mutex::new(AbsentProof::Unproven), current: Mutex::new(None),
        history: Mutex::new(HistoryStatus::Confirmed),
        visible: Mutex::new(Some(receipt)), proof: Mutex::new(Some(Original::new(owner, receipt))),
        snapshot, reads: AtomicUsize::new(0), history_reads: AtomicUsize::new(0), refreshes: AtomicUsize::new(0),
    });
    (delegate.with_mainline_authority(authority.clone()), authority, Pending { owner, receipt })
}

async fn query(delegate: &PlayerSessionDelegate, operation: u64) -> pb::MainlineQueryResp {
    let request = pb::MainlineQueryReq { character_id: 11, operation_id: Some(operation), rule_version: Some(9) };
    let MessageType::GameMainlineQueryResp(reply) = delegate.on_client_request(request.into()).await.unwrap()
    else { panic!("missing query response") };
    reply
}

fn missing(authority: &Readback, pending: Pending) -> OriginalKey {
    *authority.visible.lock().unwrap() = None;
    *authority.proof.lock().unwrap() = None;
    let request = pending.receipt.request;
    OriginalKey::new(pending.owner, request.operation, request.version)
}

async fn expect_decision(delegate: &PlayerSessionDelegate, reason: Option<pb::MainlineRejection>) {
    let reply = query(delegate, 71).await;
    assert_eq!((reply.code, reply.character_id, reply.operation_id, reply.rule_version), (409, 11, Some(71), 9));
    assert!(reply.view.is_none());
    assert_eq!(reply.outcome, reason.map(|reason| pb::mainline_query_resp::Outcome::Rejection(reason as i32)));
}

#[tokio::test]
async fn journal_saved_before_send_requires_independent_unseen_renewal_for_1521_retry() {
    use pb::MainlineRejection as Reason;
    let (delegate, authority, pending) = fixture(Outcome::Tracked).await;
    // The client saved the journal but crashed before delivery. There is no
    // server-side request, no receipt and no frozen transaction on this host.
    let key = missing(&authority, pending);
    assert!(delegate.mainline_dispatch.pending(pending.owner).is_none());
    for proof in [AbsentProof::Unproven, AbsentProof::Fresh(key)] {
        *authority.absent.lock().unwrap() = proof;
        expect_decision(&delegate, Some(Reason::ReceiptNotFound)).await;
    }
    for wrong in [
        OriginalKey { player_id: 101, ..key },
        OriginalKey { character: CharacterId(12), ..key },
        OriginalKey { operation: OperationId(id(72).unwrap()), ..key },
        OriginalKey { version: RuleVersion(NonZeroU32::new(10).unwrap()), ..key },
    ] {
        *authority.absent.lock().unwrap() = AbsentProof::UnseenRenewed(wrong);
        expect_decision(&delegate, None).await;
    }
    *authority.absent.lock().unwrap() = AbsentProof::UnseenRenewed(key);
    expect_decision(&delegate, Some(Reason::RetryOriginal)).await;
    expect_decision(&delegate, Some(Reason::RetryOriginal)).await;
    let saved = decode_write(write()).unwrap();
    assert!(AbsentProof::UnseenRenewed(key).admission(saved).is_ok());
    assert!(AbsentProof::UnseenRenewed(key).admission(Request {
        operation: OperationId(id(72).unwrap()), ..saved
    }).is_err());
    assert_eq!(authority.refreshes.load(Ordering::SeqCst), 0);
    assert!(authority.visible.lock().unwrap().is_none());
    // The read never authorizes a later write by itself. Even plain Fresh
    // is insufficient after renewal has lapsed. writes() panics if reached.
    for lost in [AbsentProof::Fresh(key), AbsentProof::Unproven] {
        *authority.absent.lock().unwrap() = lost;
        let MessageType::GameMainlineWriteResp(reply) = delegate.on_client_request(write().into()).await.unwrap()
        else { panic!("missing write response") };
        assert_eq!(reply.commit_status, CommitStatus::Unknown as i32);
        assert!(reply.outcome.is_none());
    }
}

#[tokio::test]
async fn known_payload_cannot_downgrade_to_unseen_after_a_precommit_dependency_failure() {
    let (delegate, authority, pending) = fixture(Outcome::Tracked).await;
    let key = missing(&authority, pending);
    let request = pending.receipt.request;
    *authority.absent.lock().unwrap() = AbsentProof::Retry(key, request);
    expect_decision(&delegate, Some(pb::MainlineRejection::RetryOriginal)).await;
    *authority.absent.lock().unwrap() = AbsentProof::UnseenRenewed(key);
    expect_decision(&delegate, None).await;
    let mut altered = write();
    altered.action = Some(pb::mainline_write_req::Action::SetTracking(1));
    let MessageType::GameMainlineWriteResp(reply) = delegate.on_client_request(altered.into()).await.unwrap()
    else { panic!("missing write response") };
    assert_eq!(reply.commit_status, CommitStatus::Unknown as i32);
    assert!(reply.outcome.is_none());
    *authority.absent.lock().unwrap() = AbsentProof::Retry(key, request);
    expect_decision(&delegate, Some(pb::MainlineRejection::RetryOriginal)).await;
}

#[tokio::test]
async fn missing_is_not_closed_or_retryable_and_only_1521_can_return_either_decision() {
    use pb::MainlineRejection as Reason;
    let (delegate, authority, pending) = fixture(Outcome::Tracked).await;
    let key = missing(&authority, pending);
    let request = pending.receipt.request;
    for proof in [AbsentProof::Unproven, AbsentProof::Fresh(key)] {
        *authority.absent.lock().unwrap() = proof;
        expect_decision(&delegate, Some(Reason::ReceiptNotFound)).await;
    }
    *authority.absent.lock().unwrap() = AbsentProof::Unproven;
    let MessageType::GameMainlineWriteResp(unknown) = delegate.on_client_request(write().into()).await.unwrap()
    else { panic!("missing write response") };
    assert_eq!(unknown.commit_status, CommitStatus::Unknown as i32);
    assert!(unknown.outcome.is_none());
    *authority.absent.lock().unwrap() = AbsentProof::Closed(OriginalKey { player_id: 101, ..key });
    expect_decision(&delegate, None).await;
    *authority.absent.lock().unwrap() = AbsentProof::Retry(key, request);
    expect_decision(&delegate, Some(Reason::RetryOriginal)).await;
    assert!(AbsentProof::Retry(key, request).admission(request).is_ok());
    let mut conflicting = write();
    conflicting.action = Some(pb::mainline_write_req::Action::SetTracking(1));
    for (proof, payload) in [(AbsentProof::Retry(key, request), conflicting), (AbsentProof::Closed(key), write())] {
        *authority.absent.lock().unwrap() = proof;
        let MessageType::GameMainlineWriteResp(reply) = delegate.on_client_request(payload.into()).await.unwrap()
        else { panic!("missing write response") };
        assert_eq!(reply.outcome, Some(pb::mainline_write_resp::Outcome::Rejection(Reason::OperationConflict as i32)));
    }
    expect_decision(&delegate, Some(Reason::OriginalClosed)).await;
    assert_eq!(authority.refreshes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn lost_commit_without_receipt_requires_exact_noncommit_decision_and_matching_current_snapshot() {
    use pb::MainlineRejection as Reason;

    async fn lost_commit_case(retry: bool, level: i32, exp: i64) {
        let delegate = crate::player::progress::tests::delegate().await;
        let mut initial = delegate.selected_character().unwrap().as_ref().clone();
        initial.character.level = 2;
        initial.character.exp = 8;
        delegate.shared.account.seed_selection_for_test(100, 42, initial);
        let (delegate, authority, pending) = install_readback(delegate, Outcome::Tracked);
        let key = missing(&authority, pending);
        let prior = delegate.selected_character().unwrap().as_ref().clone().into_snapshot(pending.owner.player_id);
        delegate.freeze_mainline(pending).ok().unwrap();
        let result = delegate.finish_mainline_commit(authority.as_ref(), pending,
            Err(sqlx::Error::Protocol("lost commit reply".into()))).await;
        assert!(matches!(result, Err(Failure { status: CommitStatus::Unknown, .. })));
        expect_decision(&delegate, None).await;
        *authority.absent.lock().unwrap() = AbsentProof::UnseenRenewed(key);
        expect_decision(&delegate, None).await;
        assert!(delegate.selected_character().is_none());
        assert_eq!(authority.refreshes.load(Ordering::SeqCst), 0);
        let mut different = pending.receipt.request;
        different.action = Action::Track { task: Some(TaskId(NonZeroU32::new(1).unwrap())) };
        *authority.absent.lock().unwrap() = AbsentProof::Retry(key, different);
        expect_decision(&delegate, None).await;
        let (proof, reason) = if retry {
            (AbsentProof::Retry(key, pending.receipt.request), Reason::RetryOriginal)
        } else {
            (AbsentProof::Closed(key), Reason::OriginalClosed)
        };
        *authority.absent.lock().unwrap() = proof;
        // A write cannot use the read-only resolution to thaw and execute in one step.
        let MessageType::GameMainlineWriteResp(reply) = delegate.on_client_request(write().into()).await.unwrap()
        else { panic!("missing write response") };
        assert_eq!(reply.commit_status, CommitStatus::Unknown as i32);
        assert!(reply.outcome.is_none());
        let mut current = prior.clone();
        current.character.as_mut().unwrap().level = level;
        current.character.as_mut().unwrap().exp = exp;
        let mut equipment = current.clone();
        equipment.character.as_mut().unwrap().current_weapon_id = Some(7);
        let mut other_player = current.clone();
        other_player.player_id += 1;
        let mut other_character = current.clone();
        other_character.character.as_mut().unwrap().character_id += 1;
        let mut lower_level = prior.clone();
        lower_level.character.as_mut().unwrap().level = 1;
        let mut lower_exp = prior.clone();
        lower_exp.character.as_mut().unwrap().exp = 7;
        let mut invalid_grant = current.clone();
        invalid_grant.profession_skill_authorization.as_mut().unwrap().confirmed_rule_ids.push(99);
        for invalid in [equipment, other_player, other_character, lower_level, lower_exp, invalid_grant] {
            *authority.current.lock().unwrap() = Some(invalid);
            expect_decision(&delegate, None).await;
            assert!(delegate.selected_character().is_none());
            assert!(delegate.mainline_dispatch.pending(pending.owner) == Some(pending));
        }
        *authority.current.lock().unwrap() = Some(current.clone());
        for status in [HistoryStatus::Unavailable, HistoryStatus::Pending] {
            *authority.history.lock().unwrap() = status;
            expect_decision(&delegate, None).await;
            assert!(delegate.selected_character().is_none());
        }
        *authority.history.lock().unwrap() = HistoryStatus::Confirmed;
        expect_decision(&delegate, Some(reason)).await;
        let (owner, selected) = delegate.ready_selection().unwrap();
        assert_eq!(owner, pending.owner);
        assert_eq!(selected.as_ref().clone().into_snapshot(owner.player_id), current);
        assert!(delegate.mainline_dispatch.pending(owner).is_none());
        assert_eq!(*authority.absent.lock().unwrap(), proof);
        assert!(authority.visible.lock().unwrap().is_none());
        assert_eq!(authority.history_reads.load(Ordering::SeqCst), 0);
    }

    for retry in [false, true] {
        for (level, exp) in [(2, 8), (2, 9), (3, 1)] {
            lost_commit_case(retry, level, exp).await;
        }
    }
}

#[tokio::test]
async fn observed_receipt_cannot_be_replaced_by_a_later_claim_of_noncommit() {
    let (delegate, authority, pending) = fixture(Outcome::Tracked).await;
    let prior = delegate.selected_character().unwrap().as_ref().clone().into_snapshot(pending.owner.player_id);
    delegate.freeze_mainline(pending).ok().unwrap();
    *authority.proof.lock().unwrap() = None;
    expect_decision(&delegate, None).await;
    let key = missing(&authority, pending);
    *authority.absent.lock().unwrap() = AbsentProof::Closed(key);
    *authority.current.lock().unwrap() = Some(prior);
    expect_decision(&delegate, None).await;
    assert!(delegate.selected_character().is_none());
    *authority.visible.lock().unwrap() = Some(pending.receipt);
    *authority.proof.lock().unwrap() = Some(Original::new(pending.owner, pending.receipt));
    *authority.current.lock().unwrap() = None;
    let reply = query(&delegate, 71).await;
    assert_eq!(reply.code, 0);
    assert!(matches!(reply.outcome, Some(pb::mainline_query_resp::Outcome::Receipt(_))));
}

async fn repository_delegate() -> PlayerSessionDelegate {
    let mut delegate = crate::player::progress::tests::delegate().await;
    let selected = delegate.selected_character().unwrap();
    let tables = crate::tables::tests::repository_profession_tables();
    delegate.shared = crate::game_shared::GameShared::new(
        delegate.shared.pool.clone(), Arc::new(tables), delegate.shared.session.clone(),
    );
    delegate.shared.account.account_sessions.lock().unwrap().insert(100, 42);
    delegate.shared.account.seed_selection_for_test(100, 42, selected.as_ref().clone());
    delegate
}

#[tokio::test]
async fn lost_commit_can_publish_level_derived_authorization_from_verified_history() {
    use crate::tables::{CharacterClassId, ProfessionId, TransferQualification};
    let delegate = repository_delegate().await;
    let tables = &delegate.shared.tables;
    let profession = ProfessionId(11);
    let completions = HashSet::from([tables.profession_skill_completion_key(profession).unwrap().clone()]);
    let authorization = |level| crate::repository::skills::confirmed_authorization(tables, &TransferQualification {
        base_class: CharacterClassId(1), current_profession: profession, level, confirmed_completions: &completions,
    });
    let mut initial = delegate.selected_character().unwrap().as_ref().clone();
    initial.character.profession_id = profession.0;
    initial.character.level = 1;
    initial.profession_skill_authorization = authorization(1);
    let mut current = initial.clone();
    current.character.level = 100;
    current.profession_skill_authorization = authorization(100);
    assert_ne!(initial.profession_skill_authorization, current.profession_skill_authorization);
    delegate.shared.account.seed_selection_for_test(100, 42, initial);
    let (delegate, authority, pending) = install_readback(delegate, Outcome::Tracked);
    let key = missing(&authority, pending);
    delegate.freeze_mainline(pending).ok().unwrap();
    *authority.current.lock().unwrap() = Some(current.clone().into_snapshot(key.player_id));
    *authority.absent.lock().unwrap() = AbsentProof::Closed(key);
    expect_decision(&delegate, Some(pb::MainlineRejection::OriginalClosed)).await;
    assert_eq!(delegate.selected_character().unwrap().as_ref(), &current);
}

#[tokio::test]
async fn current_view_requires_history_but_original_recovery_does_not() {
    // Unlike original-key recovery, a current view advertises the active rules.
    let delegate = repository_delegate().await;
    let version = delegate.shared.tables.mainline().rule_version().0.get();
    let (delegate, authority, _) = install_readback(delegate, Outcome::Tracked);
    let request = pb::MainlineQueryReq { character_id: 11, operation_id: None, rule_version: None };
    let MessageType::GameMainlineQueryResp(reply) = delegate.on_client_request(request.into()).await.unwrap()
    else { panic!("missing view response") };
    assert_eq!((reply.code, reply.rule_version), (409, version));
    assert!(reply.outcome.is_none() && reply.view.is_none());
    assert_eq!(authority.history_reads.load(Ordering::SeqCst), 1);
    assert_eq!(query(&delegate, 71).await.code, 0);
    assert_eq!(authority.history_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn fresh_selection_and_reread_require_independent_character_history_even_without_local_pending() {
    use protocol::types::{CharacterRoster, CharacterSummary};
    let (previous, authority, pending) = fixture(Outcome::Tracked).await;
    let candidate = authority.snapshot.clone();
    let roster = CharacterRoster { player_id: 100, characters: vec![CharacterSummary {
        character_id: 11, level: 4, ..Default::default()
    }] };
    *authority.history.lock().unwrap() = HistoryStatus::Pending;
    previous.freeze_mainline(pending).ok().unwrap();
    // Even a confirmed original cannot thaw the cache while another operation is unresolved.
    assert_eq!(query(&previous, 71).await.code, 409);
    assert!(previous.selected_character().is_none());
    drop(previous);

    let fresh = crate::player::progress::tests::delegate().await;
    assert!(fresh.mainline_snapshot_publishable(100, 11, &candidate).await);
    assert!(fresh.mainline_roster_publishable(100, &roster).await);
    let fresh = fresh.with_mainline_authority(authority.clone());
    assert!(fresh.mainline_dispatch.pending(fresh.ready_selection().unwrap().0).is_none());
    for status in [HistoryStatus::Pending, HistoryStatus::Unavailable] {
        *authority.history.lock().unwrap() = status;
        assert!(!fresh.mainline_snapshot_publishable(100, 11, &candidate).await);
        assert!(!fresh.mainline_roster_publishable(100, &roster).await);
    }
    *authority.history.lock().unwrap() = HistoryStatus::Confirmed;
    assert!(fresh.mainline_snapshot_publishable(100, 11, &candidate).await);
    assert!(fresh.mainline_roster_publishable(100, &roster).await);
    let mut changed = candidate.clone();
    changed.character.as_mut().unwrap().level += 1;
    assert!(!fresh.mainline_snapshot_publishable(100, 11, &changed).await);
    assert!(!fresh.mainline_snapshot_publishable(101, 11, &candidate).await);
    assert!(!fresh.mainline_snapshot_publishable(100, 22, &candidate).await);
    let mut changed = roster;
    changed.characters[0].level += 1;
    assert!(!fresh.mainline_roster_publishable(100, &changed).await);
}

#[tokio::test]
async fn dispatch_replay_needs_no_new_write_grant_and_preserves_original_rejection() {
    for outcome in [Outcome::Tracked, Outcome::Rejected(Rejection::TaskUnavailable)] {
        let (delegate, authority, _) = fixture(outcome).await;
        let MessageType::GameMainlineWriteResp(reply) = delegate.on_client_request(write().into()).await.unwrap()
        else { panic!("missing write response") };
        let read = query(&delegate, 71).await;
        assert_eq!(authority.reads.load(Ordering::SeqCst), 2);
        if outcome == Outcome::Tracked {
            assert_eq!((reply.code, reply.commit_status, read.code), (0, CommitStatus::Confirmed as i32, 0));
            assert!(matches!(reply.outcome, Some(pb::mainline_write_resp::Outcome::Receipt(_))));
            assert!(matches!(read.outcome, Some(pb::mainline_query_resp::Outcome::Receipt(_))));
        } else {
            assert_eq!((reply.code, reply.commit_status, read.code), (409, CommitStatus::Rejected as i32, 409));
            let reason = pb::MainlineRejection::TaskUnavailable as i32;
            assert_eq!(reply.outcome, Some(pb::mainline_write_resp::Outcome::Rejection(reason)));
            assert_eq!(read.outcome, Some(pb::mainline_query_resp::Outcome::Rejection(reason)));
        }
    }
}

#[tokio::test]
async fn visible_is_not_proof_and_only_the_exact_request_can_restore_the_selection() {
    let (delegate, authority, pending) = fixture(Outcome::Tracked).await;
    let original = Original::new(pending.owner, pending.receipt);
    *authority.proof.lock().unwrap() = None;
    let MessageType::GameMainlineWriteResp(reply) = delegate.on_client_request(write().into()).await.unwrap()
    else { panic!("missing write response") };
    assert_eq!((reply.code, reply.commit_status), (409, CommitStatus::Unknown as i32));
    assert!(reply.outcome.is_none() && delegate.selected_character().is_none());
    let mut different_action = original;
    different_action.receipt.request.action = Action::Track { task: Some(TaskId(NonZeroU32::new(1).unwrap())) };
    let mut different_outcome = original;
    different_outcome.receipt.outcome = Outcome::Rejected(Rejection::TaskUnavailable);
    for wrong in [different_action, different_outcome, Original { player_id: 101, ..original }] {
        *authority.proof.lock().unwrap() = Some(wrong);
        let read = query(&delegate, 71).await;
        assert_eq!(read.code, 409);
        assert!(read.outcome.is_none() && delegate.selected_character().is_none());
    }
    *authority.proof.lock().unwrap() = Some(original);
    assert_eq!(query(&delegate, 72).await.code, 409);
    assert_eq!(authority.refreshes.load(Ordering::SeqCst), 0);
    assert_eq!(query(&delegate, 71).await.code, 0);
    assert_eq!(delegate.selected_character().unwrap().character.level, 4);
    assert_eq!(authority.refreshes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn recovery_distinguishes_certified_absence_from_a_conflicting_payload() {
    let (delegate, authority, _) = fixture(Outcome::Tracked).await;
    let mut conflicting = write();
    conflicting.action = Some(pb::mainline_write_req::Action::SetTracking(1));
    let MessageType::GameMainlineWriteResp(reply) = delegate.on_client_request(conflicting.into()).await.unwrap()
    else { panic!("missing write response") };
    assert_eq!(reply.commit_status, CommitStatus::Rejected as i32);
    assert_eq!(reply.outcome, Some(pb::mainline_write_resp::Outcome::Rejection(
        pb::MainlineRejection::OperationConflict as i32,
    )));
    *authority.visible.lock().unwrap() = None;
    let inconsistent = query(&delegate, 71).await;
    assert_eq!(inconsistent.code, 409);
    assert!(inconsistent.outcome.is_none());
    *authority.proof.lock().unwrap() = None;
    let absent = query(&delegate, 71).await;
    assert_eq!(absent.code, 409);
    assert_eq!(absent.outcome, Some(pb::mainline_query_resp::Outcome::Rejection(
        pb::MainlineRejection::ReceiptNotFound as i32,
    )));
}

#[tokio::test]
async fn late_confirmation_cannot_refresh_a_new_selection_of_the_same_character() {
    let (delegate, authority, pending) = fixture(Outcome::Tracked).await;
    let mut next = delegate.selected_character().unwrap().as_ref().clone();
    next.character.level = 7;
    delegate.freeze_mainline(pending).ok().unwrap();
    delegate.shared.account.seed_selection_for_test(100, 42, next);
    let result = delegate.finish_mainline_commit(authority.as_ref(), pending, Ok(())).await;
    assert!(matches!(result, Err(Failure { status: CommitStatus::Unknown, .. })));
    assert_eq!(delegate.selected_character().unwrap().character.level, 7);
}

#[tokio::test]
async fn commit_ok_without_proof_and_lost_reply_both_wait_for_durable_recovery() {
    for lost in [false, true] {
        let (delegate, authority, pending) = fixture(Outcome::Tracked).await;
        let proof = authority.proof.lock().unwrap().take();
        let permit = delegate.shared.account.account_gate.acquire(pending.owner.player_id).await;
        delegate.freeze_mainline(pending).ok().unwrap();
        let commit = if lost { Err(sqlx::Error::Protocol("lost commit response".into())) } else { Ok(()) };
        let result = delegate.finish_mainline_commit(authority.as_ref(), pending, commit).await;
        drop(permit);
        assert!(matches!(result, Err(Failure { status: CommitStatus::Unknown, .. })));
        assert_eq!(authority.reads.load(Ordering::SeqCst), if lost { 0 } else { 1 });
        assert!(delegate.selected_character().is_none());
        *authority.visible.lock().unwrap() = None;
        let missing = query(&delegate, 71).await;
        assert_eq!(missing.code, 409);
        assert!(missing.outcome.is_none());
        assert_eq!(authority.refreshes.load(Ordering::SeqCst), 0);
        *authority.visible.lock().unwrap() = Some(pending.receipt);
        *authority.proof.lock().unwrap() = proof;
        assert_eq!(query(&delegate, 71).await.code, 0);
        assert_eq!(delegate.selected_character().unwrap().character.level, 4);
    }
}
