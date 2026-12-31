//! 1520–1523 run under the existing account dispatch permit. Recovery reads
//! only the original receipt; current views and mutations have separate gates.

use std::collections::HashSet;
use std::num::{NonZeroU32, NonZeroU64};

use anyhow::{Result, ensure};
use protocol::game as pb;
use protocol::types::CommitStatus;
use sqlx::{PgPool, Postgres, Transaction};
use tracing::warn;

use crate::account::{AccountPermit, SelectionRef};
use crate::tables::Difficulty;

use super::PlayerSessionDelegate;
use super::experience::ThresholdCurve;
use super::mainline::{
    AcceptAt, AcceptanceId, CharacterFacts, CharacterId, Dialogue, MainlineRules, MainlineState,
    MainlineView, NpcId, NpcPlacement, PersonalClear, Reward, RuleVersion, Step, TaskId,
};
use super::mainline_persistence::{
    self as store, Action, KnownFacts, LockedRequest, Lookup, NpcConfirmation, OperationId, Outcome,
    Rejection, Request, StoredReceipt, WriteResult,
};

fn validate_clears(clears: &HashSet<PersonalClear>, owner: SelectionRef) -> Result<()> {
    ensure!(
        clears.iter().all(|clear| clear.character == CharacterId(owner.character_id)
            && clear.target.difficulty == Difficulty::Normal),
        "mainline authority returned foreign or non-normal clear evidence"
    );
    Ok(())
}

mod ledger;
pub(super) mod publication;
pub(super) use publication::Dispatch;
use publication::{AbsentProof, Authority, Original, OriginalKey, Pending};

async fn begin_read_committed(pool: &PgPool) -> Result<Transaction<'static, Postgres>, Failure> {
    pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await.map_err(storage_error)
}

#[derive(Debug, PartialEq, Eq)]
enum Query {
    View { version: Option<RuleVersion> },
    Receipt { operation: OperationId, version: RuleVersion },
}

fn id(value: u64) -> Option<NonZeroU64> {
    // All operation, acceptance and confirmation IDs cross the SQL BIGINT boundary.
    i64::try_from(value).ok()?;
    NonZeroU64::new(value)
}

fn decode_query(req: &pb::MainlineQueryReq) -> Option<Query> {
    if req.character_id <= 0 {
        return None;
    }
    let version = match req.rule_version {
        Some(value) => Some(RuleVersion(NonZeroU32::new(value)?)),
        None => None,
    };
    Some(match req.operation_id {
        None => Query::View { version },
        Some(value) => Query::Receipt { operation: OperationId(id(value)?), version: version? },
    })
}

fn decode_npc(value: pb::MainlineNpcConfirmation) -> Option<NpcConfirmation> {
    let point = value.placement?;
    i32::try_from(point.map_id).ok()?;
    Some(NpcConfirmation {
        placement: NpcPlacement {
            town_id: NonZeroU32::new(point.map_id)?,
            slot: NonZeroU32::new(u32::try_from(point.slot).ok()?)?,
            npc_id: NpcId(NonZeroU32::new(u32::try_from(point.npc_id).ok()?)?),
        },
        accepted_enter_id: id(value.accepted_enter_id)?,
    })
}

fn decode_write(req: pb::MainlineWriteReq) -> Option<Request> {
    use pb::mainline_write_req::Action as Wire;

    if req.character_id <= 0 {
        return None;
    }
    let action = match req.action? {
        Wire::Accept(accept) => Action::Accept {
            task: TaskId(NonZeroU32::new(accept.task_id)?),
            at: match accept.npc {
                Some(npc) => Some(decode_npc(npc)?),
                None => None,
            },
        },
        Wire::Submit(submit) => Action::Submit {
            task: TaskId(NonZeroU32::new(submit.task_id)?),
            acceptance: AcceptanceId(id(submit.acceptance_id)?),
            at: decode_npc(submit.npc?)?,
        },
        Wire::SetTracking(task) => Action::Track { task: Some(TaskId(NonZeroU32::new(task)?)) },
        Wire::ClearTracking(_) => Action::Track { task: None },
    };
    Some(Request {
        operation: OperationId(id(req.operation_id)?),
        version: RuleVersion(NonZeroU32::new(req.rule_version)?),
        action,
    })
}

fn npc_wire(point: NpcPlacement) -> Result<pb::NpcPlacement> {
    Ok(pb::NpcPlacement {
        map_id: point.town_id.get(),
        slot: i32::try_from(point.slot.get())?,
        npc_id: i32::try_from(point.npc_id.0.get())?,
    })
}

fn dialogue_wire(dialogue: &Dialogue) -> pb::MainlineDialogue {
    pb::MainlineDialogue { text: dialogue.text.clone(), confirm: dialogue.confirm.clone() }
}

fn view_wire(rules: &MainlineRules, state: &MainlineState, facts: &CharacterFacts<'_>) -> Result<pb::MainlineView> {
    use pb::{mainline_accept_step::Source, mainline_task_view::Step as Wire, mainline_view::State};

    let (_, version, records, tracked) = state.snapshot();
    let view = rules.view(state, facts).map_err(|error| anyhow::anyhow!("invalid mainline view: {error:?}"))?;
    let state = match view {
        MainlineView::EndOfRelease => State::EndOfRelease(pb::MainlineEmpty {}),
        MainlineView::Current(current) => {
            let step = match current.step {
                Step::LevelRequired(level) => Wire::RequiredLevel(level.get()),
                Step::Accept(at, dialogue) => Wire::Accept(pb::MainlineAcceptStep {
                    dialogue: Some(dialogue_wire(dialogue)),
                    source: Some(match at {
                        AcceptAt::List => Source::List(pb::MainlineEmpty {}),
                        AcceptAt::Npc(point) => Source::Npc(npc_wire(point)?),
                    }),
                }),
                Step::Clear(target) => {
                    ensure!(target.difficulty == Difficulty::Normal, "invalid mainline difficulty");
                    Wire::Clear(pb::MainlineCopyTarget {
                        copy_id: target.copy.0,
                        difficulty: pb::MainlineDifficulty::Normal as i32,
                    })
                }
                Step::Submit(point, dialogue) => Wire::Submit(pb::MainlineSubmitStep {
                    npc: Some(npc_wire(point)?),
                    dialogue: Some(dialogue_wire(dialogue)),
                }),
            };
            State::Current(pb::MainlineTaskView {
                task_id: current.task.0.get(),
                title: current.title.to_owned(),
                acceptance_id: current.acceptance.map(|acceptance| acceptance.0.get()),
                preview_character_exp: match current.reward {
                    Reward::None => None,
                    Reward::CharacterExp(amount) => Some(amount.get()),
                },
                step: Some(step),
            })
        }
    };
    Ok(pb::MainlineView {
        rule_version: version.0.get(),
        submitted: records.iter().filter(|record| record.submitted).map(|record| pb::MainlineSubmittedTask {
            task_id: record.task.0.get(),
            acceptance_id: record.acceptance.0.get(),
        }).collect(),
        tracked_task_id: tracked.map(|task| task.0.get()),
        state: Some(state),
        ..Default::default()
    })
}

enum Projection {
    Receipt(pb::MainlineReceipt),
    Rejected(pb::MainlineRejection),
}

fn project_receipt(request: Request, outcome: Outcome) -> Result<Projection> {
    use pb::{MainlineOperationKind as Kind, MainlineRejection as Wire};

    let (kind, task, acceptance, exp) = match (request.action, outcome) {
        (_, Outcome::Rejected(reason)) => return Ok(Projection::Rejected(match reason {
            Rejection::WrongNpc => Wire::WrongNpc,
            Rejection::VersionMismatch => Wire::RuleVersionMismatch,
            Rejection::LevelRequired => Wire::LevelRequired,
            Rejection::TaskUnavailable => Wire::TaskUnavailable,
            Rejection::AlreadyAccepted => Wire::AlreadyAccepted,
            Rejection::NotAccepted => Wire::NotAccepted,
            Rejection::WrongAcceptance => Wire::WrongAcceptance,
            Rejection::AlreadySubmitted => Wire::AlreadySubmitted,
            Rejection::GoalIncomplete => Wire::GoalIncomplete,
            Rejection::ExperienceUnavailable | Rejection::ExperienceCarryFailed => {
                anyhow::bail!("experience dependency failure is not a terminal mainline outcome")
            }
        })),
        (Action::Accept { task, .. }, Outcome::Accepted(acceptance)) => (Kind::Accept, Some(task), Some(acceptance), None),
        (Action::Submit { task, acceptance, .. }, Outcome::Submitted(exp)) => (Kind::Submit, Some(task), Some(acceptance), exp),
        (Action::Track { task: Some(task) }, Outcome::Tracked) => (Kind::SetTracking, Some(task), None, None),
        (Action::Track { task: None }, Outcome::Tracked) => (Kind::ClearTracking, None, None, None),
        _ => anyhow::bail!("mainline receipt does not match its action"),
    };
    Ok(Projection::Receipt(pb::MainlineReceipt {
        kind: kind as i32,
        task_id: task.map(|task| task.0.get()),
        acceptance_id: acceptance.map(|value| value.0.get()),
        experience: exp.map(|grant| pb::MainlineExperienceReceipt {
            granted_exp: i64::from(grant.amount.get()),
            level_after: grant.after.level.get(),
            exp_after: grant.after.exp.get(),
        }),
    }))
}

#[derive(Clone, Copy)]
struct Failure {
    code: i32,
    message: &'static str,
    rejection: Option<pb::MainlineRejection>,
    status: CommitStatus,
}

impl Failure {
    fn reject(code: i32, message: &'static str, rejection: Option<pb::MainlineRejection>) -> Self {
        Self { code, message, rejection, status: CommitStatus::Rejected }
    }

    fn uncertain(message: &'static str) -> Self {
        Self { code: 409, message, rejection: None, status: CommitStatus::Unknown }
    }
}

fn bad_request() -> Failure { Failure::reject(400, "invalid mainline request", None) }
fn stale() -> Failure { Failure::uncertain("mainline selection or scene changed; retain the original operation") }
fn unknown() -> Failure { Failure::uncertain("mainline outcome unknown; query the original operation") }
fn wrong_character() -> Failure {
    Failure::reject(2, "selected character mismatch", Some(pb::MainlineRejection::WrongCharacter))
}
fn conflict() -> Failure {
    Failure::reject(409, "mainline operation payload conflict", Some(pb::MainlineRejection::OperationConflict))
}

impl PlayerSessionDelegate {
    fn mainline_owner(&self, character_id: i64) -> Result<SelectionRef, Failure> {
        if let Some(owner) = self.captured_selection()
            && owner.character_id == character_id
            && self.mainline_dispatch.pending(owner).is_some()
        {
            return Err(unknown());
        }
        self.write_selection(character_id).map(|(owner, _)| owner).map_err(|(code, message)| {
            if code == 2 { wrong_character() } else { Failure::reject(code, message, None) }
        })
    }

    fn mainline_owner_current(&self, owner: SelectionRef) -> bool {
        self.with_live_selection(owner, |selections| {
            selections.ready(owner.session_id).is_some_and(|(live, _)| live == owner)
        })
    }

    pub(super) async fn handle_mainline_query(
        &self,
        permit: Option<&AccountPermit>,
        req: pb::MainlineQueryReq,
    ) -> pb::MainlineQueryResp {
        use pb::mainline_query_resp::Outcome as Wire;

        let mut resp = pb::MainlineQueryResp {
            character_id: req.character_id,
            operation_id: req.operation_id,
            rule_version: if req.operation_id.is_some() { req.rule_version.unwrap_or(0) }
                else { self.shared.tables.mainline().rule_version().0.get() },
            ..Default::default()
        };
        let result = match permit {
            Some(_) => self.query_mainline(&req).await,
            None => Err(Failure::reject(401, "please log in first", None)),
        };
        match result {
            Ok(QueryResult::View(view)) => resp.view = Some(view),
            Ok(QueryResult::Original(Projection::Receipt(receipt))) => resp.outcome = Some(Wire::Receipt(receipt)),
            Ok(QueryResult::Original(Projection::Rejected(reason))) => {
                resp.code = 409;
                resp.message = "mainline operation rejected".into();
                resp.outcome = Some(Wire::Rejection(reason as i32));
            }
            Err(failure) => {
                resp.code = failure.code;
                resp.message = if req.operation_id.is_none() && failure.status == CommitStatus::Unknown {
                    "mainline view unavailable; current progress unknown".into()
                } else {
                    failure.message.into()
                };
                resp.outcome = failure.rejection.map(|reason| Wire::Rejection(reason as i32));
            }
        }
        resp
    }

    async fn query_mainline(
        &self,
        req: &pb::MainlineQueryReq,
    ) -> Result<QueryResult, Failure> {
        let query = decode_query(req).ok_or_else(bad_request)?;
        let owner = match query {
            Query::Receipt { .. } => self.recovery_owner(req.character_id)?,
            Query::View { .. } => self.mainline_owner(req.character_id)?,
        };
        let authority = self.mainline_dispatch.authority().ok_or_else(unknown)?;
        let original = CharacterId(owner.character_id);
        match query {
            Query::Receipt { operation, version } => {
                let receipt = authority.visible(&self.shared.pool, owner, operation, version)
                    .await.map_err(storage_error)?;
                if let Some(receipt) = receipt {
                    return self.verified_original(authority, owner, operation, version, receipt)
                        .await.map(QueryResult::Original);
                }
                // Only 1521 can carry these recovery decisions. Nothing here
                // submits a new request or mutates the original operation.
                Err(match self.verified_absence(authority, owner, operation, version).await? {
                    AbsentProof::Closed(_) => Failure::reject(409,
                        "original operation permanently closed; never reuse this operation ID",
                        Some(pb::MainlineRejection::OriginalClosed)),
                    AbsentProof::Retry(..) | AbsentProof::UnseenRenewed(_) => Failure {
                        rejection: Some(pb::MainlineRejection::RetryOriginal),
                        ..Failure::uncertain("original not committed; manually retry only the original operation ID and payload from the saved journal")
                    },
                    AbsentProof::Fresh(_) | AbsentProof::Unproven => receipt_not_found(),
                })
            }
            Query::View { version } => {
                let rules = self.shared.tables.mainline();
                if version.is_some_and(|version| version != rules.rule_version()) {
                    return Err(Failure::reject(409, "mainline rule version mismatch", Some(pb::MainlineRejection::RuleVersionMismatch)));
                }
                let history = authority.history().ok_or_else(unknown)?;
                // read_state holds the owned character FOR SHARE. Keep that
                // lock through history and projection on the same connection.
                let mut tx = begin_read_committed(&self.shared.pool).await?;
                let (state, level) = store::read_state(&mut tx, owner.player_id, original, rules)
                    .await.map_err(storage_error)?.ok_or_else(stale)?;
                self.require_mainline_owner(owner)?;
                let clears = store::phase_one::effective_history(&mut tx, history, owner.player_id, original)
                    .await.map_err(storage_error)?;
                validate_clears(&clears, owner).map_err(storage_error)?;
                authority.verify_view(&mut tx, owner, &state, level, &clears).await.map_err(storage_error)?;
                let mut view = view_wire(rules, &state, &CharacterFacts {
                    character: original, level, clears: &clears, town: None,
                }).map_err(storage_error)?;
                ledger::enrich(&mut tx, authority, owner, self.shared.tables.phase_one_pve(), &clears, &mut view)
                    .await.map_err(storage_error)?;
                tx.rollback().await.map_err(storage_error)?;
                self.require_mainline_owner(owner)?;
                Ok(QueryResult::View(view))
            }
        }
    }
}

enum QueryResult {
    View(pb::MainlineView),
    Original(Projection),
}

fn storage_error(error: impl std::fmt::Display) -> Failure {
    warn!("mainline authority or storage failed: {error}");
    unknown()
}

fn receipt_not_found() -> Failure {
    Failure {
        rejection: Some(pb::MainlineRejection::ReceiptNotFound),
        ..Failure::uncertain("no matching mainline receipt; retain the original operation")
    }
}

/// The rule's placement, never the placement claimed by the client. The SQL
/// planner remains the authority on the action, including duplicate submits.
/// Return the reward payable by this action, not the task preview: accepting
/// even an already cleared task pays nothing until a separate submission.
fn required_contact(
    rules: &MainlineRules,
    state: &MainlineState,
    facts: &CharacterFacts<'_>,
    action: Action,
) -> Result<Option<(NpcPlacement, NpcConfirmation, Reward)>> {
    Ok(match store::contact_plan(rules, state, facts, action)? {
        store::ContactPlan::Check(at, reward) => Some((at.placement, at, reward)),
        store::ContactPlan::Local | store::ContactPlan::Reject(_) => None,
    })
}

fn submission_curve<'a>(
    payable: Reward,
    eligible: bool,
    load: impl FnOnce() -> Option<&'a ThresholdCurve>,
) -> Result<Option<&'a ThresholdCurve>, Failure> {
    if !eligible || payable == Reward::None {
        return Ok(None);
    }
    load().map(Some).ok_or_else(|| Failure::uncertain(
        "mainline experience curve unavailable; retain the original operation",
    ))
}

impl PlayerSessionDelegate {
    pub(super) async fn handle_mainline_write(
        &self,
        permit: Option<&AccountPermit>,
        req: pb::MainlineWriteReq,
    ) -> pb::MainlineWriteResp {
        let mut resp = pb::MainlineWriteResp {
            character_id: req.character_id,
            operation_id: req.operation_id,
            rule_version: req.rule_version,
            ..Default::default()
        };
        let result = match (permit, decode_write(req)) {
            (None, _) => Err(Failure::reject(401, "please log in first", None)),
            (_, None) => Err(bad_request()),
            (Some(_), Some(request)) => self.write_mainline(resp.character_id, request).await,
        };
        finish_write(&mut resp, result);
        resp
    }

    async fn write_mainline(
        &self, character_id: i64, request: Request,
    ) -> Result<Projection, Failure> {
        let owner = self.recovery_owner(character_id)?;
        let unavailable = || Failure::reject(
            -1, "mainline writes unavailable; query prior operations by original key", None,
        );
        let authority = self.mainline_dispatch.authority().ok_or_else(unavailable)?;
        if let Some(pending) = self.mainline_dispatch.pending(owner)
            && pending.receipt.request != request
        {
            return Err(unknown());
        }
        // Replay is a read. It must not need a new grant, a curve, or a Town RPC.
        let visible = authority.visible(&self.shared.pool, owner, request.operation, request.version)
            .await.map_err(storage_error)?;
        if let Some(receipt) = visible {
            let original = self.verified_original(authority, owner, request.operation, request.version, receipt).await?;
            if receipt.request != request { return Err(conflict()); }
            return Ok(original);
        }
        if self.mainline_dispatch.pending(owner).is_some() { return Err(unknown()); }
        let admission = self.verified_absence(authority, owner, request.operation, request.version).await?;
        admission.admission(request)?;
        let publication = authority.writes().ok_or_else(unknown)?;
        let _transition = self.shared.account.try_begin_transition(&[owner.session_id]).ok_or_else(stale)?;
        let character = CharacterId(owner.character_id);
        let rules = self.shared.tables.mainline();

        // Also check across versions under the character lock. This waits out
        // an overlapping original transaction before requesting gameplay facts.
        let mut lookup_tx = begin_read_committed(&self.shared.pool).await?;
        let lookup = locked_lookup(&mut lookup_tx, owner, request).await?;
        lookup_tx.rollback().await.map_err(storage_error)?;
        self.require_mainline_owner(owner)?;
        if let Some(receipt) = resolve_lookup(request, lookup)? {
            return self.verify_replay(authority, owner, receipt).await;
        }

        // Do not hold the character row through the Town RPC. Preparation is
        // advisory; persistence will re-read current state and evaluate rules.
        let (clears, payable, prepared_state, contact) = {
            let mut tx = begin_read_committed(&self.shared.pool).await?;
            let clears = store::phase_one::effective_history(&mut tx, publication, owner.player_id, character)
                .await.map_err(storage_error)?;
            validate_clears(&clears, owner).map_err(storage_error)?;
            self.require_mainline_owner(owner)?;
            let (prepared_state, point) = if request.version != rules.rule_version()
                || matches!(request.action, Action::Track { .. })
            {
                (None, None)
            } else {
                let (state, level) = store::read_state(&mut tx, owner.player_id, character, rules)
                    .await.map_err(storage_error)?.ok_or_else(stale)?;
                let point = required_contact(rules, &state, &CharacterFacts {
                    character, level, clears: &clears, town: None,
                }, request.action).map_err(storage_error)?;
                (Some(state), point)
            };
            tx.rollback().await.map_err(storage_error)?;
            self.require_mainline_owner(owner)?;
            let (contact, payable) = match point {
                Some((placement, confirmation, reward)) => {
                    let contact = self.shared.query_town_npc_contact(
                        &self.identity, owner, placement, confirmation.accepted_enter_id,
                    ).await.map_err(storage_error)?.ok_or_else(unknown)?;
                    (Some(contact), reward)
                }
                None => (None, Reward::None),
            };
            (clears, payable, prepared_state, contact)
        };

        self.require_mainline_owner(owner)?;
        let mut tx = begin_read_committed(&self.shared.pool).await?;
        let mut locked = LockedRequest::lock(&mut tx, owner.player_id, character, request)
            .await.map_err(storage_error)?.ok_or_else(stale)?;
        let lookup = locked.lookup().await.map_err(storage_error)?;
        self.require_mainline_owner(owner)?;
        if let Some(receipt) = resolve_lookup(request, lookup)? {
            drop(locked);
            tx.rollback().await.map_err(storage_error)?;
            return self.verify_replay(authority, owner, receipt).await;
        }
        // Recheck evidence under the write lock after the unlocked Town RPC.
        let current = locked.effective_history(publication).await.map_err(storage_error)?;
        if current != clears {
            return Err(stale());
        }
        self.require_mainline_owner(owner)?;
        if let Some(prepared) = &prepared_state {
            let current = locked.load_state(rules).await.map_err(storage_error)?;
            if &current != prepared {
                return Err(stale());
            }
            self.require_mainline_owner(owner)?;
        }
        let (town, npc, contact_current) = match contact {
            Some(check) => {
                let (town, npc, current) = self.shared.consume_town_npc_contact(check).ok_or_else(stale)?;
                (Some(town), npc, Some(current))
            }
            None => (None, None, None),
        };
        // Both replay checks and the current Town proof precede curve access.
        // On missing XP authority exit before staging any task or receipt.
        let curve = submission_curve(payable, npc.is_some(), || publication.curve())?;
        let result = locked.apply(rules, KnownFacts {
            clears: &clears,
            curve,
            town,
            npc,
        }).await.map_err(storage_error)?;
        let outcome = match result {
            WriteResult::Staged(outcome) => outcome,
            WriteResult::Replay(outcome) => {
                tx.rollback().await.map_err(storage_error)?;
                return self.verify_replay(authority, owner, StoredReceipt { request, outcome }).await;
            }
            WriteResult::PayloadMismatch => return Err(conflict()),
        };
        let receipt = StoredReceipt { request, outcome };
        self.require_mainline_owner(owner)?;
        // The pre-RPC decision may have expired. The provider must additionally
        // serialize its final check with closure and other attempts through COMMIT.
        let key = OriginalKey::new(owner, request.operation, request.version);
        let current = authority.absent_proof(key).await.map_err(storage_error)?;
        if current != admission { return Err(unknown()); }
        authority.authorize_commit(&mut tx, Original::new(owner, receipt)).await.map_err(storage_error)?;
        self.require_mainline_owner(owner)?;
        if contact_current.as_ref().is_some_and(|current| !current.is_current(&self.shared)) {
            return Err(stale());
        }
        let pending = Pending { owner, receipt };
        self.freeze_mainline(pending)?;
        let commit = tx.commit().await;
        self.finish_mainline_commit(authority, pending, commit).await
    }

    async fn finish_mainline_commit(
        &self, authority: &dyn Authority, pending: Pending,
        commit: Result<(), sqlx::Error>,
    ) -> Result<Projection, Failure> {
        // Even SQL rollback does not certify the operation fence or the
        // current character snapshot. Only independent recovery can thaw it.
        commit.map_err(storage_error)?;
        self.verify_replay(authority, pending.owner, pending.receipt).await
    }

    async fn verify_replay(&self, authority: &dyn Authority, owner: SelectionRef, receipt: StoredReceipt)
        -> Result<Projection, Failure>
    {
        let request = receipt.request;
        self.verified_original(authority, owner, request.operation, request.version, receipt).await
    }

    fn require_mainline_owner(&self, owner: SelectionRef) -> Result<(), Failure> {
        self.mainline_owner_current(owner).then_some(()).ok_or_else(stale)
    }

}

async fn locked_lookup(
    tx: &mut Transaction<'_, Postgres>, owner: SelectionRef, request: Request,
) -> Result<Lookup, Failure> {
    let mut locked = LockedRequest::lock(tx, owner.player_id, CharacterId(owner.character_id), request)
        .await.map_err(storage_error)?.ok_or_else(stale)?;
    locked.lookup().await.map_err(storage_error)
}

fn resolve_lookup(request: Request, lookup: Lookup) -> Result<Option<StoredReceipt>, Failure> {
    match lookup {
        Lookup::New => Ok(None),
        Lookup::Replay(outcome) => Ok(Some(StoredReceipt { request, outcome })),
        Lookup::PayloadMismatch => Err(conflict()),
    }
}

fn finish_write(resp: &mut pb::MainlineWriteResp, result: Result<Projection, Failure>) {
    use pb::mainline_write_resp::Outcome as Wire;
    let failure = match result {
        Ok(Projection::Receipt(receipt)) => {
            resp.commit_status = CommitStatus::Confirmed as i32;
            resp.outcome = Some(Wire::Receipt(receipt));
            return;
        }
        Ok(Projection::Rejected(reason)) => Failure::reject(409, "mainline operation rejected", Some(reason)),
        Err(failure) => failure,
    };
    resp.code = failure.code;
    resp.message = failure.message.into();
    resp.commit_status = failure.status as i32;
    resp.outcome = failure.rejection.map(|reason| Wire::Rejection(reason as i32));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::{CopyId, CopyTarget};

    fn nz(value: u32) -> NonZeroU32 { NonZeroU32::new(value).unwrap() }
    fn placement() -> NpcPlacement {
        NpcPlacement { town_id: nz(41), slot: nz(1), npc_id: NpcId(nz(4)) }
    }

    #[test]
    fn malformed_requests_never_decode_to_an_alternate_action() {
        use pb::mainline_write_req::Action as Wire;
        let mut query = pb::MainlineQueryReq { character_id: 31, ..Default::default() };
        assert!(matches!(decode_query(&query), Some(Query::View { version: None })));
        query.operation_id = Some(12);
        assert!(decode_query(&query).is_none());
        query.rule_version = Some(2);
        assert_eq!(decode_query(&query), Some(Query::Receipt {
            operation: OperationId(id(12).unwrap()), version: RuleVersion(nz(2)),
        }));
        query.operation_id = Some(0);
        assert!(decode_query(&query).is_none());
        query.operation_id = Some(i64::MAX as u64 + 1);
        assert!(decode_query(&query).is_none());
        query.operation_id = None;
        query.rule_version = Some(0);
        assert!(decode_query(&query).is_none());

        let write = pb::MainlineWriteReq {
            character_id: 31, operation_id: 12, rule_version: 2, ..Default::default()
        };
        assert!(decode_write(write.clone()).is_none());
        for action in [
            Wire::SetTracking(0),
            Wire::Accept(pb::MainlineAccept { task_id: 7, npc: Some(Default::default()) }),
            Wire::Submit(pb::MainlineSubmit { task_id: 7, acceptance_id: 5, npc: None }),
            Wire::Submit(pb::MainlineSubmit {
                task_id: 7, acceptance_id: u64::MAX,
                npc: Some(pb::MainlineNpcConfirmation { placement: Some(npc_wire(placement()).unwrap()), accepted_enter_id: 10 }),
            }),
        ] {
            assert!(decode_write(pb::MainlineWriteReq { action: Some(action), ..write.clone() }).is_none());
        }
        assert_eq!(decode_write(pb::MainlineWriteReq {
            action: Some(Wire::ClearTracking(pb::MainlineEmpty {})), ..write
        }).unwrap().action, Action::Track { task: None });
    }

    #[test]
    fn receipt_projection_preserves_success_and_business_rejection() {
        let request = Request {
            operation: OperationId(id(71).unwrap()), version: RuleVersion(nz(9)),
            action: Action::Track { task: None },
        };
        let original = |outcome| project_receipt(request, outcome);
        assert!(matches!(original(Outcome::Tracked), Ok(Projection::Receipt(
            pb::MainlineReceipt { kind, task_id: None, acceptance_id: None, experience: None }
        )) if kind == pb::MainlineOperationKind::ClearTracking as i32));
        assert!(matches!(original(Outcome::Rejected(Rejection::GoalIncomplete)),
            Ok(Projection::Rejected(pb::MainlineRejection::GoalIncomplete))));
        assert!(original(Outcome::Rejected(Rejection::ExperienceUnavailable)).is_err());
        assert!(original(Outcome::Rejected(Rejection::ExperienceCarryFailed)).is_err());
    }

    #[test]
    fn only_a_new_lookup_enters_rule_and_town_processing() {
        let task = TaskId(nz(7));
        let request = Request { operation: OperationId(id(81).unwrap()), version: RuleVersion(nz(2)),
            action: Action::Accept { task, at: None } };
        assert!(matches!(resolve_lookup(request, Lookup::New), Ok(None)));
        let acceptance = AcceptanceId(id(16).unwrap());
        for outcome in [Outcome::Accepted(acceptance), Outcome::Rejected(Rejection::WrongNpc)] {
            assert!(matches!(resolve_lookup(request, Lookup::Replay(outcome)),
                Ok(Some(row)) if row == (StoredReceipt { request, outcome })));
        }
        assert!(matches!(resolve_lookup(request, Lookup::PayloadMismatch), Err(Failure {
            rejection: Some(pb::MainlineRejection::OperationConflict), ..
        })));

        let mut unresolved = pb::MainlineWriteResp::default();
        finish_write(&mut unresolved, Err(unknown()));
        assert_eq!(unresolved.commit_status, CommitStatus::Unknown as i32);
        assert!(unresolved.outcome.is_none());
        let missing = receipt_not_found();
        assert_eq!(missing.status, CommitStatus::Unknown);
        assert_eq!(missing.rejection, Some(pb::MainlineRejection::ReceiptNotFound));
    }

    #[test]
    fn submit_receipt_uses_the_original_acceptance_and_post_grant_progress() {
        use crate::player::experience::{CharacterExp, ExperienceProgress, Level};
        use store::ExperienceGrant;

        let request = Request {
            operation: OperationId(id(90).unwrap()), version: RuleVersion(nz(2)),
            action: Action::Submit {
                task: TaskId(nz(7)), acceptance: AcceptanceId(id(73).unwrap()),
                at: NpcConfirmation { placement: placement(), accepted_enter_id: id(17).unwrap() },
            },
        };
        let progress = |level, exp| ExperienceProgress { level: Level::new(level).unwrap(), exp: CharacterExp::new(exp).unwrap() };
        let grant = ExperienceGrant { amount: nz(24), before: progress(1, 8), after: progress(2, 12) };
        let Projection::Receipt(receipt) = project_receipt(request, Outcome::Submitted(Some(grant))).unwrap()
        else { panic!("missing submit receipt") };
        assert_eq!(receipt.kind, pb::MainlineOperationKind::Submit as i32);
        assert_eq!(receipt.acceptance_id, Some(73));
        assert_eq!(receipt.experience, Some(pb::MainlineExperienceReceipt { granted_exp: 24, level_after: 2, exp_after: 12 }));
    }

    #[test]
    fn repository_curve_is_only_requested_for_an_eligible_paying_submission() {
        use crate::player::experience::{Level, LevelCap, LevelThreshold};
        use crate::player::mainline::TaskRecord;

        let tables = crate::tables::tests::repository_profession_tables();
        let rules = tables.mainline();
        let character = CharacterId(31);
        let clears = HashSet::from([101, 102].map(|copy| PersonalClear {
            character, target: CopyTarget { copy: CopyId(copy), difficulty: Difficulty::Normal },
        }));
        let facts = CharacterFacts { character, level: nz(1), clears: &clears, town: None };
        let at = NpcConfirmation { placement: placement(), accepted_enter_id: id(17).unwrap() };
        let first = TaskRecord { task: TaskId(nz(1)), acceptance: AcceptanceId(id(71).unwrap()), submitted: false };
        let second = TaskRecord { task: TaskId(nz(2)), acceptance: AcceptanceId(id(72).unwrap()), submitted: false };
        let restore = |records| rules.restore(character, rules.rule_version(), records, None).unwrap();
        let submit = |record: TaskRecord| Action::Submit { task: record.task, acceptance: record.acceptance, at };
        let unexpected = || -> Option<&'static ThresholdCurve> { panic!("unexpected curve access") };

        let report = restore(vec![first]);
        let (_, _, reward) = required_contact(rules, &report, &facts, submit(first)).unwrap().unwrap();
        assert_eq!(reward, Reward::None);
        assert!(matches!(submission_curve(reward, true, unexpected), Ok(None)));

        let done = TaskRecord { submitted: true, ..first };
        let offered = restore(vec![done]);
        let accept = Action::Accept { task: second.task, at: Some(at) };
        let (_, _, preview_only) = required_contact(rules, &offered, &facts, accept).unwrap().unwrap();
        assert_eq!(preview_only, Reward::None);
        assert!(matches!(submission_curve(preview_only, true, unexpected), Ok(None)));

        let ready = restore(vec![done, second]);
        let track = Action::Track { task: Some(second.task) };
        assert_eq!(required_contact(rules, &ready, &facts, track).unwrap(), None);
        let (_, _, payable) = required_contact(rules, &ready, &facts, submit(second)).unwrap().unwrap();
        assert!(matches!(payable, Reward::CharacterExp(_)));
        assert!(matches!(submission_curve(payable, false, unexpected), Ok(None)));
        let Err(missing) = submission_curve(payable, true, || None) else {
            panic!("missing curve must stop the submission");
        };
        let mut response = pb::MainlineWriteResp::default();
        finish_write(&mut response, Err(missing));
        assert_eq!((response.code, response.commit_status), (409, CommitStatus::Unknown as i32));
        assert!(response.outcome.is_none() && response.view.is_none());

        let curve = ThresholdCurve::new(
            [(Level::new(1).unwrap(), LevelThreshold::new(750).unwrap())], LevelCap::Uncapped,
        ).unwrap();
        assert!(matches!(submission_curve(payable, true, || Some(&curve)),
            Ok(Some(loaded)) if std::ptr::eq(loaded, &curve)));
    }

    #[test]
    fn early_personal_clear_does_not_accept_and_only_rules_project_preview_and_tracking() {
        let lua = mlua::Lua::new();
        let rules = MainlineRules::parse(lua.load(r#"
            return {ruleVersion=2,minLevel=1,interaction={maxDeltaX=10,maxDeltaZ=8},tasks={
                {id=7,title="Test",accept={kind="List",text="Preview",confirm="Accept"},
                 objective={kind="Cleared",copyId=12,difficulty="Normal"},
                 submit={townId=41,placementSlot=1,npcId=4,text="Report",confirm="Submit"},
                 reward={kind="CharacterExp",amount=24}}
            }}
        "#).eval().unwrap()).unwrap();
        use pb::{mainline_task_view::Step as Wire, mainline_view::State};
        let character = CharacterId(31);
        let clears = HashSet::from([PersonalClear { character, target: CopyTarget { copy: CopyId(12), difficulty: Difficulty::Normal } }]);
        let facts = CharacterFacts { character, level: nz(1), clears: &clears, town: None };
        let mut state = rules.start(character);
        let view = view_wire(&rules, &state, &facts).unwrap();
        assert!(view.submitted.is_empty());
        assert!(view.tracked_task_id.is_none());
        assert!(matches!(view.state, Some(State::Current(pb::MainlineTaskView {
            step: Some(Wire::Accept(_)), acceptance_id: None, preview_character_exp: Some(24), ..
        }))));

        let task = TaskId(nz(7));
        let acceptance = AcceptanceId(id(8).unwrap());
        rules.accept(&mut state, &facts, task, acceptance, None).unwrap();
        rules.track(&mut state, &facts, Some(task)).unwrap();
        let view = view_wire(&rules, &state, &facts).unwrap();
        assert_eq!(view.tracked_task_id, Some(7));
        assert!(view.submitted.is_empty());
        assert!(matches!(view.state, Some(State::Current(pb::MainlineTaskView {
            step: Some(Wire::Submit(_)), acceptance_id: Some(8), preview_character_exp: Some(24), ..
        }))));
        let at = NpcConfirmation { placement: placement(), accepted_enter_id: id(17).unwrap() };
        let submit = Action::Submit { task, acceptance, at };
        assert_eq!(required_contact(&rules, &state, &facts, submit).unwrap(),
            Some((placement(), at, Reward::CharacterExp(nz(24)))));
        let missing = HashSet::new();
        let missing_facts = CharacterFacts { clears: &missing, ..facts };
        assert_eq!(required_contact(&rules, &state, &missing_facts, submit).unwrap(), None);
        let store::ContactPlan::Reject(reason) = store::contact_plan(&rules, &state, &missing_facts, submit).unwrap()
        else { panic!("missing goal must reject before Town") };
        assert_eq!(reason, Rejection::GoalIncomplete);
        let request = Request { operation: OperationId(id(71).unwrap()), version: rules.rule_version(), action: submit };
        // The same action is now eligible, but its original key still replays the rejection.
        assert!(required_contact(&rules, &state, &facts, submit).unwrap().is_some());
        let stored = resolve_lookup(request, Lookup::Replay(Outcome::Rejected(reason))).ok().flatten().unwrap();
        assert!(matches!(project_receipt(stored.request, stored.outcome),
            Ok(Projection::Rejected(pb::MainlineRejection::GoalIncomplete))));
        for (action, reason) in [
            (Action::Accept { task, at: Some(at) }, Rejection::AlreadyAccepted),
            (Action::Submit { task: TaskId(nz(9)), acceptance, at }, Rejection::NotAccepted),
            (Action::Submit { task, acceptance: AcceptanceId(id(9).unwrap()), at }, Rejection::WrongAcceptance),
        ] {
            assert_eq!(store::contact_plan(&rules, &state, &facts, action).unwrap(), store::ContactPlan::Reject(reason));
        }
    }
}
