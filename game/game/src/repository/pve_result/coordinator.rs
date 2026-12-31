//! The input is an original courier key, never an unverified payload. An
//! existing or uncertain item is resolved read-only. After loss of the caller's
//! response (including cancellation), resume with `resolve`, not `receive`.
//! A new write is allowed only on a fresh, independently fenced absence finding.
//! Neither the outer commit nor a Game publication confirms a Battle ACK.

use sqlx::PgPool;

use super::*;
use super::inbox::InboxRow;
use crate::domain::phase_one_evidence::{PendingSettlement, VerifiedPersonalProgress};
use crate::player::phase_one_projection::{self as player, Projection, Publication};

pub(crate) struct ReceiptCoordinator<'a> {
    pool: &'a PgPool,
    authority: &'a dyn InboxAuthority,
}

impl<'a> ReceiptCoordinator<'a> {
    pub(crate) fn new(pool: &'a PgPool, authority: &'a dyn InboxAuthority) -> Self {
        Self { pool, authority }
    }

    /// A local hit can prevent a write but cannot authorize a readback. A miss
    /// still goes through transfer, the independent finding and the unique key.
    pub(crate) async fn receive(&self, key: ItemKey) -> Result<PublishedItem> {
        let mut outer = self.pool.begin().await?;
        if let Some(existing) = InboxRow::load(&mut outer, key).await? {
            outer.rollback().await?;
            return self.read_back(key, Some(&existing)).await;
        }
        let staging = stage_delivery(&mut outer, self.authority, key).await?;
        let expected = InboxRow::load(&mut outer, key).await?.context("missing staged phase-one item")?;
        match staging {
            Staging::Unchanged => outer.rollback().await?,
            Staging::Written => {
                if let Err(error) = outer.commit().await {
                    // COMMIT may have reached the server. Never submit the item
                    // again here, not even when the next local read sees no row.
                    return self.read_back(key, Some(&expected)).await.with_context(|| {
                        format!("unresolved phase-one commit for {key:?}; read-only recovery required: {error}")
                    });
                }
            }
        }
        self.read_back(key, Some(&expected)).await
    }

    /// Re-entry after timeout, restart or disputed commit. No transfer, insert,
    /// delivery fallback or substitution of another run/generation is possible.
    pub(crate) async fn resolve(&self, key: ItemKey) -> Result<PublishedItem> {
        self.read_back(key, None).await
    }

    async fn read_back(&self, key: ItemKey, expected: Option<&InboxRow>) -> Result<PublishedItem> {
        let mut reader = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY").execute(&mut *reader).await?;
        let item = read_received(&mut reader, self.authority, key).await?;
        if let Some(expected) = expected { expected.matches(key, &item)?; }
        reader.commit().await?;
        Ok(item)
    }
}

/// No payloads, award amounts, current party or upstream writes from the host.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ProjectionStep {
    Clear { terminal: ItemKey },
    Seal { terminal: ItemKey, seal: ItemKey },
    Experience { terminal: ItemKey, seal: ItemKey },
}

impl ProjectionStep {
    fn terminal(self) -> Result<ItemKey> {
        let (terminal, seal) = match self {
            Self::Clear { terminal } => (terminal, None),
            Self::Seal { terminal, seal } | Self::Experience { terminal, seal } => (terminal, Some(seal)),
        };
        ensure!(terminal.fact == Fact::Terminal, "expected phase-one terminal key");
        if let Some(seal) = seal {
            ensure!(seal.fact == Fact::Seal && seal.run == terminal.run && seal.generation == terminal.generation,
                "mismatched phase-one seal key");
        }
        Ok(terminal)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProjectionState {
    Ineligible,
    Absent,
    Committed,
}

/// Pin the exact authenticated originals across the write and its readback.
enum Original {
    Clear(VerifiedPersonalProgress),
    Seal(PendingSettlement),
    Experience(PendingSettlement),
}

impl Original {
    async fn load(receipts: &ReceiptCoordinator<'_>, step: ProjectionStep) -> Result<Option<Self>> {
        let terminal = receipts.resolve(step.terminal()?).await?;
        let (seal, action): (ItemKey, fn(PendingSettlement) -> Self) = match step {
            ProjectionStep::Clear { .. } => {
                return VerifiedPersonalProgress::from_published(&terminal)
                    .map(|progress| progress.map(Self::Clear))
                    .map_err(|error| anyhow::anyhow!("invalid phase-one terminal receipt: {error:?}"));
            }
            ProjectionStep::Seal { seal, .. } => (seal, Self::Seal),
            ProjectionStep::Experience { seal, .. } => (seal, Self::Experience),
        };
        let seal = receipts.resolve(seal).await?;
        let pending = PendingSettlement::from_published(&terminal, &seal)
            .map_err(|error| anyhow::anyhow!("invalid phase-one settlement receipts: {error:?}"))?;
        Ok(pending.map(action))
    }

    async fn recover(&self, db: &mut PgConnection, publication: &dyn Publication) -> Result<bool> {
        // Recovery owns the dependency chain: XP requires a published seal,
        // seal requires a published clear, clear never depends on either.
        match self {
            Self::Clear(progress) => publication.recover_clear(db, progress).await,
            Self::Seal(pending) => publication.recover_seal(db, pending).await,
            Self::Experience(pending) => Ok(publication.recover_experience(db, pending).await?.is_some()),
        }
    }
}

fn staged<T>(projection: Projection<T>) -> Staging {
    match projection {
        Projection::Staged(_) => Staging::Written,
        Projection::Replay(_) => Staging::Unchanged,
    }
}

/// Player staging rechecks the transaction and dependencies under the owner lock.
async fn stage_published(
    outer: &mut Transaction<'_, Postgres>,
    publication: &dyn Publication,
    original: &Original,
) -> Result<Staging> {
    Ok(match original {
        Original::Clear(progress) => staged(player::stage_clear(outer, publication, progress).await?),
        Original::Seal(pending) => staged(player::stage_seal(outer, publication, pending).await?),
        Original::Experience(pending) => staged(player::stage_experience(outer, publication, pending).await?),
    })
}

pub(crate) struct ProjectionCoordinator<'a> {
    receipts: ReceiptCoordinator<'a>,
    publication: &'a dyn Publication,
}

enum Submission {
    Replay,
    Commit(Result<(), sqlx::Error>),
}

impl<'a> ProjectionCoordinator<'a> {
    pub(crate) fn new(receipts: ReceiptCoordinator<'a>, publication: &'a dyn Publication) -> Self {
        Self { receipts, publication }
    }

    /// One new attempt only. Never cascade into another step or retry a write.
    pub(crate) async fn process(&self, step: ProjectionStep) -> Result<ProjectionState> {
        let Some(original) = Original::load(&self.receipts, step).await? else {
            return Ok(ProjectionState::Ineligible);
        };
        project_once(|| self.read_back(&original), || self.submit(&original)).await
    }

    /// Restart, cancellation or lost reply: even an authenticated absence is
    /// returned to the host without attempting a new transaction to write it.
    pub(crate) async fn resolve(&self, step: ProjectionStep) -> Result<ProjectionState> {
        let Some(original) = Original::load(&self.receipts, step).await? else {
            return Ok(ProjectionState::Ineligible);
        };
        Ok(if self.read_back(&original).await? { ProjectionState::Committed } else { ProjectionState::Absent })
    }

    async fn read_back(&self, original: &Original) -> Result<bool> {
        let mut reader = self.receipts.pool.begin().await?;
        sqlx::query("SET TRANSACTION READ ONLY").execute(&mut *reader).await?;
        let committed = original.recover(&mut reader, self.publication).await?;
        reader.commit().await?;
        Ok(committed)
    }

    // Distinguish a failed stage from an uncertain COMMIT. The latter must
    // always go through a fresh reader, as must a replay discovered under lock.
    async fn submit(&self, original: &Original) -> Result<Submission> {
        let mut outer = self.receipts.pool.begin().await?;
        match stage_published(&mut outer, self.publication, original).await? {
            Staging::Written => Ok(Submission::Commit(outer.commit().await)),
            Staging::Unchanged => {
                outer.rollback().await?;
                Ok(Submission::Replay)
            }
        }
    }
}

async fn project_once<R, W>(
    read: impl Fn() -> R,
    submit: impl FnOnce() -> W,
) -> Result<ProjectionState>
where
    R: Future<Output = Result<bool>>,
    W: Future<Output = Result<Submission>>,
{
    if read().await? { return Ok(ProjectionState::Committed); }
    let commit = submit().await?;
    let confirmed = read().await.and_then(|found| {
        ensure!(found, "phase-one projection absent after submission");
        Ok(ProjectionState::Committed)
    });
    match commit {
        Submission::Replay | Submission::Commit(Ok(())) => confirmed,
        Submission::Commit(Err(error)) => confirmed
            .with_context(|| format!("unresolved phase-one projection commit: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::{Cell, RefCell}, future::ready};

    use super::*;

    #[test]
    fn clear_needs_only_terminal_and_later_steps_require_matching_piece_keys() {
        let id = |n| NonZeroU64::new(n).unwrap();
        let terminal = ItemKey {
            run: OriginalRunKey { battle_id: 3, party_dungeon_id: 4 },
            generation: id(5), fact: Fact::Terminal, original_record: id(6),
        };
        let seal = ItemKey { fact: Fact::Seal, original_record: id(7), ..terminal };
        assert_eq!(ProjectionStep::Clear { terminal }.terminal().unwrap(), terminal);
        assert!(ProjectionStep::Clear { terminal: seal }.terminal().is_err());
        assert_eq!(ProjectionStep::Seal { terminal, seal }.terminal().unwrap(), terminal);
        assert_eq!(ProjectionStep::Experience { terminal, seal }.terminal().unwrap(), terminal);
        for wrong in [
            terminal,
            ItemKey { fact: Fact::Wrap, ..seal },
            ItemKey { generation: id(9), ..seal },
            ItemKey { run: OriginalRunKey { party_dungeon_id: 8, ..seal.run }, ..seal },
        ] {
            assert!(ProjectionStep::Seal { terminal, seal: wrong }.terminal().is_err());
            assert!(ProjectionStep::Experience { terminal, seal: wrong }.terminal().is_err());
        }
    }

    #[tokio::test]
    async fn existing_unknown_and_unproven_upstream_never_submit() {
        for initial in [Ok(true), Err(anyhow::anyhow!("unknown")), Err(anyhow::anyhow!("missing upstream"))] {
            let committed = initial.is_ok();
            let only = RefCell::new(Some(initial));
            let result = project_once(
                || ready(only.borrow_mut().take().expect("unexpected second read")),
                || async { panic!("unexpected write") },
            ).await;
            if committed {
                assert_eq!(result.unwrap(), ProjectionState::Committed);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn failed_downstream_step_cannot_restage_or_undo_committed_upstream_steps() {
        let committed = Cell::new(0);
        let attempt = |step: i32, fail: bool| {
            let committed = &committed;
            project_once(
                move || ready(match committed.get() {
                    n if n >= step => Ok(true),
                    n if n == step - 1 => Ok(false),
                    _ => Err(anyhow::anyhow!("unpublished prerequisite")),
                }),
                move || {
                    assert_eq!(committed.get(), step - 1);
                    if fail { return ready(Err(anyhow::anyhow!("stage rejected"))); }
                    committed.set(step);
                    ready(Ok(Submission::Commit(Ok(()))))
                },
            )
        };
        assert!(attempt(2, false).await.is_err());
        assert_eq!(attempt(1, false).await.unwrap(), ProjectionState::Committed);
        assert!(attempt(3, false).await.is_err());
        assert!(attempt(2, true).await.is_err());
        assert_eq!(committed.get(), 1);
        assert_eq!(attempt(2, false).await.unwrap(), ProjectionState::Committed);
        assert!(attempt(3, true).await.is_err());
        assert_eq!(committed.get(), 2);
        assert_eq!(attempt(1, true).await.unwrap(), ProjectionState::Committed);
        assert_eq!(attempt(3, false).await.unwrap(), ProjectionState::Committed);
    }

    #[tokio::test]
    async fn replay_and_both_commit_outcomes_require_a_fresh_positive_read_without_retry() {
        for outcome in [None, Some(true), Some(false)] {
            for found in [Some(true), Some(false), None] {
                let events = RefCell::new(Vec::new());
                let result = project_once(
                    || {
                        let mut events = events.borrow_mut();
                        let first = events.is_empty();
                        events.push("read");
                        ready(if first { Ok(false) } else { found.context("unknown readback") })
                    },
                    || {
                        events.borrow_mut().push("submit");
                        ready(Ok(match outcome {
                            None => Submission::Replay,
                            Some(true) => Submission::Commit(Ok(())),
                            Some(false) => Submission::Commit(Err(sqlx::Error::PoolClosed)),
                        }))
                    },
                ).await;
                assert_eq!(events.into_inner(), ["read", "submit", "read"]);
                assert_eq!(result.ok(), (found == Some(true)).then_some(ProjectionState::Committed));
            }
        }
    }
}
