//! One fixed character-XP line per original order. The owning transaction
//! verifies account ownership, eligibility and (for a run) the closing evidence,
//! locks the character and original order, then commits progression, the line
//! receipt and source completion together. No inventory or mailbox write occurs.

use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};

use super::experience::{CharacterExp, ExperienceError, ExperienceProgress, Level, ThresholdCurve};
use super::mainline::{AcceptanceId, CharacterId, RuleVersion, TaskId};
use crate::domain::phase_one_evidence::OriginalRunKey;

pub(crate) mod inputs;

/// Neither request identity nor a rule, content or line revision opens a new order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum OrderKey {
    Mainline {
        character: CharacterId,
        task: TaskId,
        acceptance: AcceptanceId,
    },
    DungeonFixed {
        character: CharacterId,
        run: OriginalRunKey,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ExperienceLine {
    /// The inline task reward has one named field, not an array position.
    MainlineCharacterExp,
    Configured {
        reward_id: NonZeroU32,
        line_id: NonZeroU32,
    },
}

/// Frozen contents, not a new deduplication key. One typed line excludes empty
/// lists, duplicate XP lines and unsupported attachments from this entry point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExperienceOrder {
    key: OrderKey,
    line: ExperienceLine,
    version: NonZeroU64,
    amount: NonZeroU32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExperienceGrant {
    pub amount: NonZeroU32,
    pub before: ExperienceProgress,
    pub after: ExperienceProgress,
}

/// Only a definitive lookup under the original key can yield Pending. A task
/// may lock its entitlement in the same transaction as the first posting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrderState {
    Pending(ExperienceOrder),
    Committed(ExperienceOrder, ExperienceGrant),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "only Post may update progression; Replay returns the stored receipt"]
pub(crate) enum GrantPlan {
    Post(ExperienceGrant),
    Replay(ExperienceGrant),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrantError {
    InvalidSource,
    OrderUnknown,
    OrderConflict,
    ExperienceUnavailable,
    ExperienceCarryFailed(ExperienceError),
    UnappliedExperience(CharacterExp),
}

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSource => f.write_str("invalid experience reward source"),
            Self::OrderUnknown => f.write_str("unknown experience order status"),
            Self::OrderConflict => f.write_str("experience order conflict"),
            Self::ExperienceUnavailable => f.write_str("experience threshold unavailable"),
            Self::ExperienceCarryFailed(error) => write!(f, "experience carry failed: {error}"),
            Self::UnappliedExperience(exp) => write!(f, "unapplied experience: {}", exp.get()),
        }
    }
}

impl std::error::Error for GrantError {}

impl ExperienceOrder {
    pub(crate) fn mainline(
        character: CharacterId,
        task: TaskId,
        acceptance: AcceptanceId,
        version: RuleVersion,
        amount: NonZeroU32,
    ) -> Result<Self, GrantError> {
        if character.0 <= 0 || i64::try_from(acceptance.0.get()).is_err() {
            return Err(GrantError::InvalidSource);
        }
        Ok(Self {
            key: OrderKey::Mainline {
                character,
                task,
                acceptance,
            },
            line: ExperienceLine::MainlineCharacterExp,
            version: version.0.into(),
            amount,
        })
    }

    pub(crate) fn dungeon_fixed(
        character: CharacterId,
        run: OriginalRunKey,
        version: NonZeroU64,
        reward_id: NonZeroU32,
        line_id: NonZeroU32,
        amount: NonZeroU32,
    ) -> Result<Self, GrantError> {
        if character.0 <= 0 || run.battle_id == 0 || run.party_dungeon_id == 0 {
            return Err(GrantError::InvalidSource);
        }
        Ok(Self {
            key: OrderKey::DungeonFixed { character, run },
            line: ExperienceLine::Configured { reward_id, line_id },
            version,
            amount,
        })
    }

    pub(crate) fn key(self) -> OrderKey {
        self.key
    }

    pub(crate) fn line(self) -> ExperienceLine {
        self.line
    }

    pub(crate) fn version(self) -> NonZeroU64 {
        self.version
    }

    pub(crate) fn amount(self) -> NonZeroU32 {
        self.amount
    }

    /// A committed receipt describes the original transition, not today's
    /// character state. Do not re-run it against a newly loaded curve or level.
    pub(crate) fn plan(
        self,
        state: OrderState,
        locked_character: CharacterId,
        level: i32,
        exp: i64,
        curve: Option<&ThresholdCurve>,
    ) -> Result<GrantPlan, GrantError> {
        let owner = match self.key {
            OrderKey::Mainline { character, .. } | OrderKey::DungeonFixed { character, .. } => {
                character
            }
        };
        if owner != locked_character {
            return Err(GrantError::OrderConflict);
        }
        match state {
            OrderState::Unknown => Err(GrantError::OrderUnknown),
            OrderState::Committed(original, grant)
                if original == self && grant.amount == self.amount =>
            {
                Ok(GrantPlan::Replay(grant))
            }
            OrderState::Pending(original) if original == self => {
                plan_grant(level, exp, curve, self.amount).map(GrantPlan::Post)
            }
            OrderState::Pending(_) | OrderState::Committed(_, _) => Err(GrantError::OrderConflict),
        }
    }
}

/// Shared carry for a single positive XP line after source-specific deduplication.
/// Missing inputs keep the order unpaid; even an explicit cap cannot discard XP.
pub(crate) fn plan_grant(
    level: i32,
    exp: i64,
    curve: Option<&ThresholdCurve>,
    amount: NonZeroU32,
) -> Result<ExperienceGrant, GrantError> {
    let curve = curve.ok_or(GrantError::ExperienceUnavailable)?;
    let before = ExperienceProgress {
        level: Level::new(level).map_err(GrantError::ExperienceCarryFailed)?,
        exp: CharacterExp::new(exp).map_err(GrantError::ExperienceCarryFailed)?,
    };
    let outcome = curve
        .apply_grants(before, [CharacterExp::from(amount)])
        .map_err(|error| match error {
            ExperienceError::MissingThreshold(_) => GrantError::ExperienceUnavailable,
            _ => GrantError::ExperienceCarryFailed(error),
        })?;
    if outcome.unapplied_exp.get() != 0 {
        return Err(GrantError::UnappliedExperience(outcome.unapplied_exp));
    }
    Ok(ExperienceGrant {
        amount,
        before,
        after: outcome.progress,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::experience::{LevelCap, LevelThreshold};

    const OWNER: CharacterId = CharacterId(13);

    fn nz(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    fn task() -> ExperienceOrder {
        ExperienceOrder::mainline(
            OWNER,
            TaskId(nz(5)),
            AcceptanceId(NonZeroU64::new(19).unwrap()),
            RuleVersion(nz(8)),
            nz(11),
        )
        .unwrap()
    }

    fn fixed(run: u64, version: u64, line: u32, amount: u32) -> ExperienceOrder {
        ExperienceOrder::dungeon_fixed(
            OWNER,
            OriginalRunKey {
                battle_id: 7,
                party_dungeon_id: run,
            },
            NonZeroU64::new(version).unwrap(),
            nz(23),
            nz(line),
            nz(amount),
        )
        .unwrap()
    }

    fn curve(rows: &[(i32, i64)], cap: LevelCap) -> ThresholdCurve {
        ThresholdCurve::new(
            rows.iter().map(|&(level, required)| {
                (Level::new(level).unwrap(), LevelThreshold::new(required).unwrap())
            }),
            cap,
        )
        .unwrap()
    }

    #[test]
    fn full_bag_does_not_block_xp_or_require_mail_on_either_source() {
        // Neither capacity nor an attachment destination is an input to an XP
        // order. A full inventory and an empty one have the same transition.
        let curve = curve(&[(1, 4), (2, 8), (3, 12)], LevelCap::Uncapped);
        for order in [task(), fixed(19, 8, 5, 11)] {
            let pending = OrderState::Pending(order);
            let GrantPlan::Post(receipt) = order.plan(pending, OWNER, 1, 3, Some(&curve)).unwrap()
            else {
                panic!("new order must produce one XP posting");
            };
            assert_eq!(receipt.amount, nz(11));
            assert_eq!((receipt.before.level.get(), receipt.before.exp.get()), (1, 3));
            assert_eq!((receipt.after.level.get(), receipt.after.exp.get()), (3, 2));
            let paid = OrderState::Committed(order, receipt);
            assert_eq!(
                order.plan(paid, OWNER, 9, 1, None),
                Ok(GrantPlan::Replay(receipt)),
            );
        }
    }

    #[test]
    fn changed_contents_cannot_open_a_second_line_or_replace_an_original() {
        let original = fixed(19, 8, 5, 11);
        let curve = curve(&[(1, 40)], LevelCap::Uncapped);
        let receipt = plan_grant(1, 0, Some(&curve), nz(11)).unwrap();
        for changed in [fixed(19, 9, 5, 11), fixed(19, 8, 6, 11), fixed(19, 8, 5, 12)] {
            assert_eq!(original.key(), changed.key());
            for state in [
                OrderState::Pending(original),
                OrderState::Committed(original, receipt),
            ] {
                assert_eq!(
                    changed.plan(state, OWNER, 1, 0, Some(&curve)),
                    Err(GrantError::OrderConflict),
                );
            }
        }
        assert_ne!(original.key(), fixed(20, 8, 5, 11).key());
        assert_ne!(original.key(), task().key());
        assert_ne!(original.line(), task().line());
    }

    #[test]
    fn task_version_and_amount_are_frozen_but_not_part_of_the_order_key() {
        let original = task();
        let pending = OrderState::Pending(original);
        for changed in [
            ExperienceOrder { amount: nz(12), ..original },
            ExperienceOrder { version: NonZeroU64::new(9).unwrap(), ..original },
        ] {
            assert_eq!(changed.key(), original.key());
            assert_eq!(
                changed.plan(pending, OWNER, 1, 0, None),
                Err(GrantError::OrderConflict),
            );
        }
    }

    #[test]
    fn rejects_invalid_original_identifiers_before_planning() {
        let invalid = ExperienceOrder::mainline(
            OWNER,
            TaskId(nz(5)),
            AcceptanceId(NonZeroU64::MAX),
            RuleVersion(nz(8)),
            nz(11),
        );
        assert_eq!(invalid, Err(GrantError::InvalidSource));
        let missing_run = OriginalRunKey {
            battle_id: 0,
            party_dungeon_id: 19,
        };
        assert_eq!(
            ExperienceOrder::dungeon_fixed(
                OWNER,
                missing_run,
                task().version(),
                nz(23),
                nz(5),
                task().amount(),
            ),
            Err(GrantError::InvalidSource),
        );
    }

    #[test]
    fn wrong_owner_unknown_state_and_inconsistent_receipt_fail_closed() {
        let order = task();
        let curve = curve(&[(1, 40)], LevelCap::Uncapped);
        let wrong = plan_grant(1, 0, Some(&curve), nz(10)).unwrap();
        assert_eq!(
            order.plan(OrderState::Committed(order, wrong), OWNER, 1, 0, None),
            Err(GrantError::OrderConflict),
        );
        assert_eq!(
            order.plan(OrderState::Pending(order), CharacterId(14), 1, 0, Some(&curve)),
            Err(GrantError::OrderConflict),
        );
        assert_eq!(
            order.plan(OrderState::Unknown, OWNER, 1, 0, Some(&curve)),
            Err(GrantError::OrderUnknown),
        );
    }

    #[test]
    fn missing_destination_or_capped_remainder_never_posts_a_partial_order() {
        let partial = curve(&[(1, 4), (2, 8)], LevelCap::Uncapped);
        let capped = curve(&[(1, 4), (2, 8)], LevelCap::Capped(Level::new(3).unwrap()));
        for input in [None, Some(&partial)] {
            assert_eq!(
                plan_grant(1, 1, input, nz(11)),
                Err(GrantError::ExperienceUnavailable),
            );
        }
        assert_eq!(
            plan_grant(1, 3, Some(&capped), nz(11)),
            Err(GrantError::UnappliedExperience(CharacterExp::new(2).unwrap())),
        );
        let exact = plan_grant(1, 1, Some(&capped), nz(11)).unwrap();
        assert_eq!((exact.after.level.get(), exact.after.exp.get()), (3, 0));
    }
}
