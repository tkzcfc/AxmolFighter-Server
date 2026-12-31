//! Stage-one SQL storage, not an authority adapter. No production caller.
//!
//! Use on an isolated fixture or from the eventual authority adapter. The
//! adapter owns original-session validation, current NPC eligibility, the
//! durable personal-clear source, and publication/recovery after outer commit.
//! A stored or staged receipt is data, not a durable authority credential.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::num::{NonZeroU32, NonZeroU64};

use anyhow::{Context, Result, bail, ensure};
use sqlx::{Acquire, PgConnection, Postgres, Transaction};

use super::experience::{CharacterExp, ExperienceProgress, Level, ThresholdCurve};
use super::mainline::{
    AcceptAt, AcceptanceId, CharacterFacts, CharacterId, MainlineRules, MainlineState, MainlineView, NpcEligibility, Step,
    NpcId, NpcPlacement, PersonalClear, Reward, RuleError, RuleVersion, TaskId, TaskRecord,
    TownPresence,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OperationId(pub NonZeroU64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Request {
    pub operation: OperationId,
    pub version: RuleVersion,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Accept { task: TaskId, at: Option<NpcConfirmation> },
    Submit { task: TaskId, acceptance: AcceptanceId, at: NpcConfirmation },
    Track { task: Option<TaskId> },
}

/// Original request payload, never an eligibility credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NpcConfirmation {
    pub placement: NpcPlacement,
    pub accepted_enter_id: NonZeroU64,
}

/// Only a consumed Town verdict supplies `town`. With that binding, `None`
/// eligibility means a definitive negative; without it there is no verdict.
/// No coordinates, battle messages, or evidence constructors are accepted here.
pub(crate) struct KnownFacts<'a> {
    pub clears: &'a HashSet<PersonalClear>,
    pub town: Option<TownPresence>,
    pub npc: Option<NpcEligibility>,
    pub curve: Option<&'a ThresholdCurve>,
}

pub(crate) use super::reward::ExperienceGrant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Accepted(AcceptanceId),
    Submitted(Option<ExperienceGrant>),
    Tracked,
    Rejected(Rejection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rejection {
    WrongNpc,
    VersionMismatch,
    LevelRequired,
    TaskUnavailable,
    AlreadyAccepted,
    NotAccepted,
    WrongAcceptance,
    AlreadySubmitted,
    GoalIncomplete,
    ExperienceUnavailable,
    ExperienceCarryFailed,
}

impl Rejection {
    fn code(self) -> &'static str {
        match self {
            Self::WrongNpc => "wrong_npc",
            Self::VersionMismatch => "version_mismatch",
            Self::LevelRequired => "level_required",
            Self::TaskUnavailable => "task_unavailable",
            Self::AlreadyAccepted => "already_accepted",
            Self::NotAccepted => "not_accepted",
            Self::WrongAcceptance => "wrong_acceptance",
            Self::AlreadySubmitted => "already_submitted",
            Self::GoalIncomplete => "goal_incomplete",
            Self::ExperienceUnavailable => "experience_unavailable",
            Self::ExperienceCarryFailed => "experience_carry_failed",
        }
    }

    fn decode(code: &str) -> Result<Self> {
        Ok(match code {
            "wrong_npc" => Self::WrongNpc,
            "version_mismatch" => Self::VersionMismatch,
            "level_required" => Self::LevelRequired,
            "task_unavailable" => Self::TaskUnavailable,
            "already_accepted" => Self::AlreadyAccepted,
            "not_accepted" => Self::NotAccepted,
            "wrong_acceptance" => Self::WrongAcceptance,
            "already_submitted" => Self::AlreadySubmitted,
            "goal_incomplete" => Self::GoalIncomplete,
            "experience_unavailable" => Self::ExperienceUnavailable,
            "experience_carry_failed" => Self::ExperienceCarryFailed,
            _ => bail!("unknown persisted mainline result"),
        })
    }

    fn from_rules(error: RuleError) -> Result<Self> {
        Ok(match error {
            RuleError::WrongNpc => Self::WrongNpc,
            RuleError::RuleVersionMismatch => Self::VersionMismatch,
            RuleError::LevelRequired => Self::LevelRequired,
            RuleError::TaskUnavailable => Self::TaskUnavailable,
            RuleError::AlreadyAccepted => Self::AlreadyAccepted,
            RuleError::NotAccepted => Self::NotAccepted,
            RuleError::WrongAcceptance => Self::WrongAcceptance,
            RuleError::AlreadySubmitted => Self::AlreadySubmitted,
            RuleError::GoalIncomplete => Self::GoalIncomplete,
            RuleError::WrongCharacter | RuleError::InvalidState | RuleError::DuplicateAcceptance => {
                bail!("inconsistent mainline evaluation: {error:?}")
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lookup {
    New,
    Replay(Outcome),
    PayloadMismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StoredReceipt {
    pub request: Request,
    pub outcome: Outcome,
}

/// Read an owned character's mainline and level from the same transaction
/// state. The shared parent lock keeps a concurrent mainline write out until
/// the caller finishes the read. No rows are initialized on query.
pub(crate) async fn read_state(
    transaction: &mut Transaction<'_, Postgres>,
    player_id: i64,
    character: CharacterId,
    rules: &MainlineRules,
) -> Result<Option<(MainlineState, NonZeroU32)>> {
    ensure!(player_id > 0 && character.0 > 0, "invalid mainline owner identity");
    require_read_committed(transaction).await?;
    let level: Option<i32> = sqlx::query_scalar(
        "SELECT level FROM characters WHERE player_id = $1 AND id = $2 FOR SHARE",
    )
    .bind(player_id)
    .bind(character.0)
    .fetch_optional(&mut **transaction)
    .await?;
    let Some(level) = level else { return Ok(None) };
    let header = read_header(transaction, character).await?;
    let state = restore(transaction, character, rules, header).await?;
    Ok(Some((state, decode_u32(i64::from(level))?)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "staged mainline data is not an acknowledgement of outer commit"]
pub(crate) enum WriteResult {
    Staged(Outcome),
    Replay(Outcome),
    PayloadMismatch,
}

struct RequestFields {
    version: i64,
    kind: String,
    task: Option<i64>,
    acceptance: Option<i64>,
    town: Option<i64>,
    slot: Option<i64>,
    npc: Option<i64>,
    enter: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct ReceiptRow {
    rule_version: i64,
    kind: String,
    task_id: Option<i64>,
    requested_acceptance_id: Option<i64>,
    npc_town_id: Option<i64>,
    npc_slot: Option<i64>,
    npc_id: Option<i64>,
    accepted_enter_id: Option<i64>,
    result: String,
    accepted_id: Option<i64>,
    amount: Option<i64>,
    level_before: Option<i32>,
    exp_before: Option<i64>,
    level_after: Option<i32>,
    exp_after: Option<i64>,
}

impl ReceiptRow {
    fn decode(self, operation: OperationId) -> Result<StoredReceipt> {
        let request = RequestFields {
            version: self.rule_version, kind: self.kind, task: self.task_id,
            acceptance: self.requested_acceptance_id, town: self.npc_town_id,
            slot: self.npc_slot, npc: self.npc_id, enter: self.accepted_enter_id,
        }.decode(operation)?;
        let grant = match (self.amount, self.level_before, self.exp_before, self.level_after, self.exp_after) {
            (Some(amount), Some(level_before), Some(exp_before), Some(level_after), Some(exp_after)) => {
                Some(ExperienceGrant {
                    amount: decode_u32(amount)?,
                    before: progression(level_before, exp_before)?,
                    after: progression(level_after, exp_after)?,
                })
            }
            (None, None, None, None, None) => None,
            _ => bail!("incomplete persisted mainline experience grant"),
        };
        ensure!(grant.is_some() == (self.result == "submitted_exp"), "mainline receipt and grant disagree");
        let outcome = match self.result.as_str() {
            "accepted" => Outcome::Accepted(AcceptanceId(decode_id(
                self.accepted_id.context("mainline acceptance missing from receipt")?,
            )?)),
            "submitted_no_reward" | "submitted_exp" => Outcome::Submitted(grant),
            "tracked" => Outcome::Tracked,
            code => Outcome::Rejected(Rejection::decode(code)?),
        };
        Ok(StoredReceipt { request, outcome })
    }
}

/// Query data by the original owned character, operation and version, without
/// re-evaluating the request. A found row is not an authority credential and
/// an absent row does not resolve an uncertain commit.
pub(crate) async fn read_receipt(
    connection: &mut PgConnection,
    player_id: i64,
    character: CharacterId,
    operation: OperationId,
    version: RuleVersion,
) -> Result<Option<StoredReceipt>> {
    ensure!(player_id > 0 && character.0 > 0, "invalid mainline owner identity");
    fetch_receipt(connection, player_id, character, operation, Some(version)).await
}

async fn fetch_receipt(
    connection: &mut PgConnection,
    player_id: i64,
    character: CharacterId,
    operation: OperationId,
    version: Option<RuleVersion>,
) -> Result<Option<StoredReceipt>> {
    let row: Option<ReceiptRow> = sqlx::query_as(
        "SELECT r.rule_version, r.kind, r.task_id, r.requested_acceptance_id,
                r.npc_town_id, r.npc_slot, r.npc_id, r.accepted_enter_id, r.result, r.accepted_id,
                g.amount, g.level_before, g.exp_before, g.level_after, g.exp_after
           FROM character_mainline_receipts r
           JOIN characters c ON c.id = r.character_id
           LEFT JOIN character_mainline_exp_grants g
             ON g.character_id = r.character_id AND g.operation_id = r.operation_id
          WHERE c.player_id = $1 AND c.id = $2 AND r.operation_id = $3
            AND ($4::BIGINT IS NULL OR r.rule_version = $4)",
    )
    .bind(player_id)
    .bind(character.0)
    .bind(encode_id(operation.0)?)
    .bind(version.map(|version| i64::from(version.0.get())))
    .fetch_optional(connection)
    .await?;
    row.map(|row| row.decode(operation)).transpose()
}

impl RequestFields {
    fn encode(request: Request) -> Result<Self> {
        let (kind, task, acceptance, at) = match request.action {
            Action::Accept { task, at } => ("accept", Some(task), None, at),
            Action::Submit { task, acceptance, at } => (
                "submit", Some(task), Some(encode_id(acceptance.0)?), Some(at),
            ),
            Action::Track { task } => ("track", task, None, None),
        };
        Ok(Self {
            version: i64::from(request.version.0.get()),
            kind: kind.into(),
            task: task.map(task_key),
            acceptance,
            town: at.map(|at| i64::from(at.placement.town_id.get())),
            slot: at.map(|at| i64::from(at.placement.slot.get())),
            npc: at.map(|at| i64::from(at.placement.npc_id.0.get())),
            enter: at.map(|at| encode_id(at.accepted_enter_id)).transpose()?,
        })
    }

    fn decode(&self, operation: OperationId) -> Result<Request> {
        let at = match (self.town, self.slot, self.npc, self.enter) {
            (Some(town), Some(slot), Some(npc), Some(enter)) => Some(NpcConfirmation {
                placement: NpcPlacement { town_id: decode_u32(town)?, slot: decode_u32(slot)?, npc_id: NpcId(decode_u32(npc)?) },
                accepted_enter_id: decode_id(enter)?,
            }),
            (None, None, None, None) => None,
            _ => bail!("invalid persisted mainline NPC request"),
        };
        let task = self.task.map(decode_u32).transpose()?.map(TaskId);
        let acceptance = self.acceptance.map(decode_id).transpose()?.map(AcceptanceId);
        let action = match (self.kind.as_str(), task, acceptance, at) {
            ("accept", Some(task), None, at) => Action::Accept { task, at },
            ("submit", Some(task), Some(acceptance), Some(at)) => Action::Submit { task, acceptance, at },
            ("track", task, None, None) => Action::Track { task },
            _ => bail!("invalid persisted mainline request"),
        };
        Ok(Request { operation, version: RuleVersion(decode_u32(self.version)?), action })
    }
}

fn encode_id(id: NonZeroU64) -> Result<i64> {
    i64::try_from(id.get()).context("mainline ID exceeds PostgreSQL BIGINT")
}

fn decode_id(id: i64) -> Result<NonZeroU64> {
    NonZeroU64::new(u64::try_from(id)?).context("zero persisted mainline ID")
}

fn decode_u32(id: i64) -> Result<NonZeroU32> {
    NonZeroU32::new(u32::try_from(id)?).context("zero persisted mainline value")
}

fn task_key(task: TaskId) -> i64 {
    i64::from(task.0.get())
}

/// One original character/request under its parent row lock. This owns a
/// savepoint so an unexpected error or cancellation cannot leave partial
/// success in an outer transaction that the caller later commits.
pub(crate) struct LockedRequest<'a> {
    tx: Transaction<'a, Postgres>,
    player_id: i64,
    character: CharacterId,
    request: Request,
    operation: i64,
    fields: RequestFields,
    level: i32,
    exp: i64,
}

impl<'a> LockedRequest<'a> {
    /// `None` means missing or not owned. For execution plus same-key recovery,
    /// use a fresh READ COMMITTED outer transaction against the original owner.
    pub(crate) async fn lock(
        outer: &'a mut Transaction<'_, Postgres>,
        player_id: i64,
        character: CharacterId,
        request: Request,
    ) -> Result<Option<Self>> {
        ensure!(player_id > 0 && character.0 > 0, "invalid mainline owner identity");
        let operation = encode_id(request.operation.0)?;
        let fields = RequestFields::encode(request)?;
        let mut tx = outer.begin().await?;
        require_read_committed(&mut tx).await?;
        let parent: Option<(i32, i64)> = sqlx::query_as(
            "SELECT level, exp FROM characters WHERE player_id = $1 AND id = $2 FOR UPDATE",
        )
        .bind(player_id)
        .bind(character.0)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((level, exp)) = parent else {
            tx.rollback().await?;
            return Ok(None);
        };
        Ok(Some(Self { tx, player_id, character, request, operation, fields, level, exp }))
    }

    /// Check before requesting fresh facts. No rules, proof or XP curve are
    /// needed to replay a successful or permanently rejected request.
    pub(crate) async fn lookup(&mut self) -> Result<Lookup> {
        let row = fetch_receipt(&mut self.tx, self.player_id, self.character, self.request.operation, None).await?;
        Ok(match row {
            None => Lookup::New,
            Some(row) if row.request == self.request => Lookup::Replay(row.outcome),
            Some(_) => Lookup::PayloadMismatch,
        })
    }

    /// Stage one request in the outer transaction. Never use this result as
    /// publication authority. On an unknown commit, re-read the exact request
    /// in a fresh transaction; a missing row is not a success receipt.
    pub(crate) async fn apply(mut self, rules: &MainlineRules, known: KnownFacts<'_>) -> Result<WriteResult> {
        match self.lookup().await? {
            Lookup::Replay(outcome) => {
                self.tx.rollback().await?;
                return Ok(WriteResult::Replay(outcome));
            }
            Lookup::PayloadMismatch => {
                self.tx.rollback().await?;
                return Ok(WriteResult::PayloadMismatch);
            }
            Lookup::New => {}
        }
        let plan = match self.plan(rules, known).await? {
            Ok(plan) => plan,
            Err(reason) => Plan::Reject(reason),
        };
        let outcome = plan.outcome();
        self.insert_receipt(outcome).await?;
        self.write_plan(plan).await?;
        self.tx.commit().await?; // Releases the savepoint; does not commit the outer transaction.
        Ok(WriteResult::Staged(outcome))
    }

    /// Read state under the same owned lock, without changing tracking or XP.
    pub(crate) async fn load_state(&mut self, rules: &MainlineRules) -> Result<MainlineState> {
        let header = read_header(&mut self.tx, self.character).await?;
        restore(&mut self.tx, self.character, rules, header).await
    }

    async fn plan(&mut self, rules: &MainlineRules, known: KnownFacts<'_>) -> Result<Result<Plan, Rejection>> {
        let header = read_header(&mut self.tx, self.character).await?;
        let active_version = rules.rule_version();
        if self.request.version != active_version
            || header.is_some_and(|(version, _)| version != self.fields.version)
        {
            return Ok(Err(Rejection::VersionMismatch));
        }
        let mut state = restore(&mut self.tx, self.character, rules, header).await?;
        let facts = CharacterFacts {
            character: self.character,
            level: decode_u32(i64::from(self.level))?,
            clears: known.clears,
            town: known.town,
        };
        let npc = match contact_plan(rules, &state, &facts, self.request.action)? {
            ContactPlan::Reject(reason) => return Ok(Err(reason)),
            ContactPlan::Local => {
                ensure!(known.npc.is_none(), "unexpected NPC eligibility for local action");
                None
            }
            ContactPlan::Check(at, _) => {
                let Some(npc) = checked_npc(&facts, known.npc, at)? else {
                    return Ok(Err(Rejection::WrongNpc));
                };
                Some(npc)
            }
        };
        let plan = match self.request.action {
            Action::Accept { task, .. } => {
                let (_, _, records, _) = state.snapshot();
                let previous = records.last().map(|record| record.task);
                let acceptance = next_acceptance(records)?;
                match rules.accept(&mut state, &facts, task, acceptance, npc) {
                    Ok(()) => Plan::Accept { task, previous, acceptance },
                    Err(RuleError::WrongNpc) => bail!("inconsistent Town acceptance proof"),
                    Err(error) => return Ok(Err(Rejection::from_rules(error)?)),
                }
            }
            Action::Submit { task, acceptance, .. } => {
                let npc = npc.context("missing Town submission proof")?;
                let submission = match rules.submit(&state, &facts, task, acceptance, npc) {
                    Ok(submission) => submission,
                    Err(RuleError::WrongNpc) => bail!("inconsistent Town submission proof"),
                    Err(error) => return Ok(Err(Rejection::from_rules(error)?)),
                };
                let grant = match submission.reward {
                    Reward::None => None,
                    Reward::CharacterExp(amount) => match plan_grant(self.level, self.exp, known.curve, amount) {
                        Ok(grant) => Some(grant),
                        Err(reason) => bail!("mainline experience settlement unavailable: {reason:?}"),
                    },
                };
                Plan::Submit { task, acceptance, tracked: submission.next.snapshot().3, grant }
            }
            Action::Track { task } => {
                match rules.track(&mut state, &facts, task) {
                    Ok(()) => Plan::Track(state.snapshot().3),
                    Err(error) => return Ok(Err(Rejection::from_rules(error)?)),
                }
            }
        };
        Ok(Ok(plan))
    }

    async fn insert_receipt(&mut self, outcome: Outcome) -> Result<()> {
        let (result, accepted_id) = match outcome {
            Outcome::Accepted(id) => ("accepted", Some(encode_id(id.0)?)),
            Outcome::Submitted(None) => ("submitted_no_reward", None),
            Outcome::Submitted(Some(_)) => ("submitted_exp", None),
            Outcome::Tracked => ("tracked", None),
            Outcome::Rejected(reason) => (reason.code(), None),
        };
        sqlx::query(
            "INSERT INTO character_mainline_receipts (
                character_id, operation_id, rule_version, kind, task_id, requested_acceptance_id,
                npc_town_id, npc_slot, npc_id, accepted_enter_id, result, accepted_id
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(self.character.0)
        .bind(self.operation)
        .bind(self.fields.version)
        .bind(&self.fields.kind)
        .bind(self.fields.task)
        .bind(self.fields.acceptance)
        .bind(self.fields.town)
        .bind(self.fields.slot)
        .bind(self.fields.npc)
        .bind(self.fields.enter)
        .bind(result)
        .bind(accepted_id)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    async fn ensure_header(&mut self) -> Result<()> {
        sqlx::query(
            "INSERT INTO character_mainline (character_id, rule_version) VALUES ($1, $2)
             ON CONFLICT (character_id) DO NOTHING",
        )
        .bind(self.character.0)
        .bind(self.fields.version)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    async fn write_tracking(&mut self, task: Option<TaskId>) -> Result<()> {
        let update = sqlx::query(
            "UPDATE character_mainline SET tracked_task_id = $3
              WHERE character_id = $1 AND rule_version = $2",
        )
        .bind(self.character.0)
        .bind(self.fields.version)
        .bind(task.map(task_key))
        .execute(&mut *self.tx)
        .await?;
        ensure!(update.rows_affected() == 1, "mainline tracking update lost its target");
        Ok(())
    }

    async fn write_plan(&mut self, plan: Plan) -> Result<()> {
        match plan {
            Plan::Reject(_) => {}
            Plan::Track(task) => {
                self.ensure_header().await?;
                self.write_tracking(task).await?;
            }
            Plan::Accept { task, previous, acceptance } => {
                self.ensure_header().await?;
                sqlx::query(
                    "INSERT INTO character_mainline_tasks (
                         character_id, rule_version, task_id, previous_task_id, acceptance_id, accepted_operation_id
                     ) VALUES ($1, $2, $3, $4, $5, $6)",
                )
                .bind(self.character.0)
                .bind(self.fields.version)
                .bind(task_key(task))
                .bind(previous.map(task_key))
                .bind(encode_id(acceptance.0)?)
                .bind(self.operation)
                .execute(&mut *self.tx)
                .await?;
            }
            Plan::Submit { task, acceptance, tracked, grant } => {
                let acceptance = encode_id(acceptance.0)?;
                let update = sqlx::query(
                    "UPDATE character_mainline_tasks SET submitted_operation_id = $5
                      WHERE character_id = $1 AND rule_version = $2 AND task_id = $3
                        AND acceptance_id = $4 AND submitted_operation_id IS NULL",
                )
                .bind(self.character.0)
                .bind(self.fields.version)
                .bind(task_key(task))
                .bind(acceptance)
                .bind(self.operation)
                .execute(&mut *self.tx)
                .await?;
                ensure!(update.rows_affected() == 1, "mainline submission lost its target");
                self.write_tracking(tracked).await?;
                if let Some(grant) = grant {
                    self.write_grant(acceptance, grant).await?;
                }
            }
        }
        Ok(())
    }

    async fn write_grant(&mut self, acceptance: i64, grant: ExperienceGrant) -> Result<()> {
        write_progression(&mut self.tx, self.player_id, self.character, grant).await?;
        sqlx::query(
            "INSERT INTO character_mainline_exp_grants (
                character_id, acceptance_id, operation_id, amount, level_before, exp_before, level_after, exp_after
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(self.character.0)
        .bind(acceptance)
        .bind(self.operation)
        .bind(i64::from(grant.amount.get()))
        .bind(grant.before.level.get())
        .bind(grant.before.exp.get())
        .bind(grant.after.level.get())
        .bind(grant.after.exp.get())
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }
}

async fn write_progression(
    connection: &mut PgConnection,
    player_id: i64,
    character: CharacterId,
    grant: ExperienceGrant,
) -> Result<()> {
    let update = sqlx::query(
        "UPDATE characters SET level = $3, exp = $4, updated_at = NOW()
          WHERE player_id = $1 AND id = $2 AND level = $5 AND exp = $6",
    )
    .bind(player_id)
    .bind(character.0)
    .bind(grant.after.level.get())
    .bind(grant.after.exp.get())
    .bind(grant.before.level.get())
    .bind(grant.before.exp.get())
    .execute(connection)
    .await?;
    ensure!(update.rows_affected() == 1, "character XP update lost its starting state");
    Ok(())
}

async fn require_read_committed(connection: &mut PgConnection) -> Result<()> {
    let isolation: String = sqlx::query_scalar("SHOW transaction_isolation")
        .fetch_one(connection)
        .await?;
    ensure!(isolation == "read committed", "mainline storage requires READ COMMITTED");
    Ok(())
}

type Header = (i64, Option<i64>);

async fn read_header(connection: &mut PgConnection, character: CharacterId) -> Result<Option<Header>> {
    Ok(sqlx::query_as(
        "SELECT rule_version, tracked_task_id FROM character_mainline WHERE character_id = $1",
    )
    .bind(character.0)
    .fetch_optional(connection)
    .await?)
}

async fn restore(
    connection: &mut PgConnection,
    character: CharacterId,
    rules: &MainlineRules,
    header: Option<Header>,
) -> Result<MainlineState> {
    let Some((version, tracked)) = header else { return Ok(rules.start(character)) };
    let rows = sqlx::query_as(
        "SELECT task_id, previous_task_id, acceptance_id, submitted_operation_id
           FROM character_mainline_tasks WHERE character_id = $1",
    )
    .bind(character.0)
    .fetch_all(connection)
    .await?;
    rules.restore(
        character,
        RuleVersion(decode_u32(version)?),
        ordered_records(rows)?,
        tracked.map(decode_u32).transpose()?.map(TaskId),
    )
    .map_err(|error| anyhow::anyhow!("invalid persisted mainline state: {error:?}"))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ContactPlan {
    Local,
    Reject(Rejection),
    Check(NpcConfirmation, Reward),
}

/// Preparation only selects the RPC. Only the repeat evaluation under the
/// owned write lock can turn a deterministic failure into a receipt.
pub(super) fn contact_plan(
    rules: &MainlineRules, state: &MainlineState, facts: &CharacterFacts<'_>, action: Action,
) -> Result<ContactPlan> {
    use ContactPlan::{Check, Local, Reject};
    let view = rules.view(state, facts).map_err(|e| anyhow::anyhow!("invalid mainline context: {e:?}"))?;
    let records = state.snapshot().2;
    Ok(match action {
        Action::Track { .. } => Local,
        Action::Accept { task, at } => {
            if records.iter().any(|record| record.task == task) {
                return Ok(Reject(Rejection::AlreadyAccepted));
            }
            let MainlineView::Current(current) = view else { return Ok(Reject(Rejection::TaskUnavailable)) };
            if current.task != task { return Ok(Reject(Rejection::TaskUnavailable)); }
            match (current.step, at) {
                (Step::LevelRequired(_), _) => Reject(Rejection::LevelRequired),
                (Step::Accept(AcceptAt::List, _), None) => Local,
                (Step::Accept(AcceptAt::Npc(point), _), Some(at)) if at.placement == point => Check(at, Reward::None),
                (Step::Accept(..), _) => Reject(Rejection::WrongNpc),
                _ => Reject(Rejection::TaskUnavailable),
            }
        }
        Action::Submit { task, acceptance, at } => {
            let Some(record) = records.iter().find(|record| record.task == task) else {
                return Ok(Reject(Rejection::NotAccepted));
            };
            if record.acceptance != acceptance { return Ok(Reject(Rejection::WrongAcceptance)); }
            if record.submitted { return Ok(Reject(Rejection::AlreadySubmitted)); }
            let MainlineView::Current(current) = view else { return Ok(Reject(Rejection::TaskUnavailable)) };
            ensure!(current.task == task, "inconsistent active mainline task");
            match current.step {
                Step::Submit(point, _) if at.placement == point => Check(at, current.reward),
                Step::Submit(..) => Reject(Rejection::WrongNpc),
                _ => Reject(Rejection::GoalIncomplete),
            }
        }
    })
}

fn checked_npc(
    facts: &CharacterFacts<'_>, npc: Option<NpcEligibility>, request: NpcConfirmation,
) -> Result<Option<NpcEligibility>> {
    let town = facts.town.context("missing Town verdict")?;
    ensure!(town.character == facts.character && town.town_id == request.placement.town_id
        && town.enter_id == request.accepted_enter_id, "inconsistent Town binding");
    ensure!(npc.as_ref().is_none_or(|proof| proof.placement() == request.placement),
        "inconsistent Town placement");
    Ok(npc)
}

#[test]
fn town_negative_requires_a_matching_consumed_verdict() {
    let nz = |value| NonZeroU32::new(value).unwrap();
    let character = CharacterId(31);
    let placement = NpcPlacement { town_id: nz(41), slot: nz(1), npc_id: NpcId(nz(4)) };
    let town = TownPresence { character, town_id: placement.town_id, instance_id: 8, scene_id: 9,
        enter_id: NonZeroU64::new(17).unwrap() };
    let at = NpcConfirmation { placement, accepted_enter_id: town.enter_id };
    let clears = HashSet::new();
    let mut facts = CharacterFacts { character, level: nz(1), clears: &clears, town: None };
    assert!(checked_npc(&facts, None, at).is_err());
    facts.town = Some(TownPresence { character: CharacterId(32), ..town });
    assert!(checked_npc(&facts, None, at).is_err());
    facts.town = Some(town);
    let stale = NpcConfirmation { accepted_enter_id: NonZeroU64::new(18).unwrap(), ..at };
    assert!(checked_npc(&facts, None, stale).is_err());
    assert!(checked_npc(&facts, None, at).unwrap().is_none());
    let proof = |slot| NpcEligibility::from_town(NpcPlacement { slot: nz(slot), ..placement }, town);
    assert!(checked_npc(&facts, proof(2), at).is_err());
    assert!(checked_npc(&facts, proof(1), at).unwrap().is_some());
}

enum Plan {
    Reject(Rejection),
    Track(Option<TaskId>),
    Accept { task: TaskId, previous: Option<TaskId>, acceptance: AcceptanceId },
    Submit { task: TaskId, acceptance: AcceptanceId, tracked: Option<TaskId>, grant: Option<ExperienceGrant> },
}

impl Plan {
    fn outcome(&self) -> Outcome {
        match *self {
            Self::Reject(reason) => Outcome::Rejected(reason),
            Self::Track(_) => Outcome::Tracked,
            Self::Accept { acceptance, .. } => Outcome::Accepted(acceptance),
            Self::Submit { grant, .. } => Outcome::Submitted(grant),
        }
    }
}

type StoredTask = (i64, Option<i64>, i64, Option<i64>);

fn ordered_records(rows: Vec<StoredTask>) -> Result<Vec<TaskRecord>> {
    let mut by_previous = HashMap::new();
    for (task, previous, acceptance, submitted) in rows {
        let record = TaskRecord {
            task: TaskId(decode_u32(task)?),
            acceptance: AcceptanceId(decode_id(acceptance)?),
            submitted: submitted.map(decode_id).transpose()?.is_some(),
        };
        ensure!(by_previous.insert(previous, record).is_none(), "forked mainline history");
    }
    let mut records = Vec::with_capacity(by_previous.len());
    let mut previous = None;
    while let Some(record) = by_previous.remove(&previous) {
        previous = Some(task_key(record.task));
        records.push(record);
    }
    ensure!(by_previous.is_empty(), "disconnected mainline history");
    Ok(records)
}

fn next_acceptance(records: &[TaskRecord]) -> Result<AcceptanceId> {
    // Scoped to the original character, independent of the request number.
    let highest = records.iter().map(|record| record.acceptance.0.get()).max().unwrap_or(0);
    let next = highest.checked_add(1).and_then(NonZeroU64::new).context("mainline acceptance exhausted")?;
    encode_id(next)?;
    Ok(AcceptanceId(next))
}

fn progression(level: i32, exp: i64) -> Result<ExperienceProgress> {
    Ok(ExperienceProgress { level: Level::new(level)?, exp: CharacterExp::new(exp)? })
}

fn plan_grant(
    level: i32,
    exp: i64,
    curve: Option<&ThresholdCurve>,
    amount: NonZeroU32,
) -> Result<ExperienceGrant, Rejection> {
    super::reward::plan_grant(level, exp, curve, amount).map_err(|error| match error {
        super::reward::GrantError::ExperienceUnavailable => Rejection::ExperienceUnavailable,
        _ => Rejection::ExperienceCarryFailed,
    })
}

pub(crate) mod phase_one;

#[cfg(test)]
mod tests;
