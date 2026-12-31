//! Character progression only. The caller supplies the curve and commits the
//! result with its source reward. XP is neither an inventory nor a mail reward;
//! the committed level is for future battle setups, not an active battle.
#![allow(dead_code)] // Authoritative threshold data is supplied outside the rule module.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Level(i32);

impl Level {
    pub(crate) fn new(value: i32) -> Result<Self, ExperienceError> {
        if value <= 0 {
            return Err(ExperienceError::InvalidLevel(value));
        }
        Ok(Self(value))
    }

    pub(crate) fn get(self) -> i32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CharacterExp(i64);

impl CharacterExp {
    const ZERO: Self = Self(0);

    pub(crate) fn new(value: i64) -> Result<Self, ExperienceError> {
        if value < 0 {
            return Err(ExperienceError::InvalidExp(value));
        }
        Ok(Self(value))
    }

    pub(crate) fn get(self) -> i64 {
        self.0
    }
}

impl From<NonZeroU32> for CharacterExp {
    fn from(value: NonZeroU32) -> Self {
        Self(i64::from(value.get()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LevelThreshold(i64);

impl LevelThreshold {
    pub(crate) fn new(value: i64) -> Result<Self, ExperienceError> {
        if value <= 0 {
            return Err(ExperienceError::InvalidThreshold(value));
        }
        Ok(Self(value))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExperienceProgress {
    pub(crate) level: Level,
    /// Earned toward the next level, not lifetime XP. Must be zero at a cap.
    pub(crate) exp: CharacterExp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LevelCap {
    Uncapped,
    Capped(Level),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "commit progression only after checking the unapplied experience"]
pub(crate) struct ExperienceOutcome {
    pub(crate) progress: ExperienceProgress,
    /// Nonzero only at an explicit cap. The caller must decide whether to
    /// accept that outcome or reject the whole reward transaction.
    pub(crate) unapplied_exp: CharacterExp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExperienceError {
    InvalidLevel(i32),
    InvalidExp(i64),
    InvalidThreshold(i64),
    EmptyCurve,
    DuplicateThreshold(Level),
    ThresholdAtOrAboveCap { level: Level, cap: Level },
    MissingThreshold(Level),
    InvalidCurrentExp(ExperienceProgress),
    LevelAboveCap { level: Level, cap: Level },
    ExpOverflow,
    LevelOverflow(Level),
}

impl fmt::Display for ExperienceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidLevel(level) => write!(f, "invalid character level {level}"),
            Self::InvalidExp(exp) => write!(f, "invalid character experience {exp}"),
            Self::InvalidThreshold(exp) => write!(f, "invalid experience threshold {exp}"),
            Self::EmptyCurve => f.write_str("empty experience threshold curve"),
            Self::DuplicateThreshold(Level(level)) => {
                write!(f, "duplicate experience threshold at level {level}")
            }
            Self::ThresholdAtOrAboveCap {
                level: Level(level),
                cap: Level(cap),
            } => {
                write!(f, "experience threshold at level {level} is at or above cap {cap}")
            }
            Self::MissingThreshold(Level(level)) => {
                write!(f, "missing experience threshold at level {level}")
            }
            Self::InvalidCurrentExp(ExperienceProgress {
                level: Level(level),
                exp: CharacterExp(exp),
            }) => {
                write!(f, "invalid current experience {exp} at level {level}")
            }
            Self::LevelAboveCap {
                level: Level(level),
                cap: Level(cap),
            } => {
                write!(f, "character level {level} is above cap {cap}")
            }
            Self::ExpOverflow => f.write_str("character experience overflow"),
            Self::LevelOverflow(Level(level)) => write!(f, "cannot advance character level {level}"),
        }
    }
}

impl std::error::Error for ExperienceError {}

#[derive(Debug)]
pub(crate) struct ThresholdCurve {
    thresholds: BTreeMap<Level, LevelThreshold>,
    cap: LevelCap,
}

impl ThresholdCurve {
    /// Each entry is the XP required to advance *from* that level. The caller
    /// may supply a contiguous interval, in any order. The last row is not a
    /// cap; even an exact crossing needs a destination row or an explicit cap.
    pub(crate) fn new(
        thresholds: impl IntoIterator<Item = (Level, LevelThreshold)>,
        cap: LevelCap,
    ) -> Result<Self, ExperienceError> {
        let mut by_level = BTreeMap::new();
        for (level, threshold) in thresholds {
            if let LevelCap::Capped(cap) = cap
                && level >= cap
            {
                return Err(ExperienceError::ThresholdAtOrAboveCap { level, cap });
            }
            if by_level.insert(level, threshold).is_some() {
                return Err(ExperienceError::DuplicateThreshold(level));
            }
        }
        let mut levels = by_level.keys().copied();
        let mut previous = levels.next().ok_or(ExperienceError::EmptyCurve)?;
        for level in levels {
            // BTreeMap keys strictly increase, so the predecessor cannot be MAX.
            let expected = Level(previous.get() + 1);
            if level != expected {
                return Err(ExperienceError::MissingThreshold(expected));
            }
            previous = level;
        }
        Ok(Self {
            thresholds: by_level,
            cap,
        })
    }

    /// Computes one candidate update for the entire batch from the current
    /// character state. The current XP plus all grants must fit the persisted
    /// integer domain before any thresholds are applied. Errors yield no update.
    pub(crate) fn apply_grants(
        &self,
        current: ExperienceProgress,
        grants: impl IntoIterator<Item = CharacterExp>,
    ) -> Result<ExperienceOutcome, ExperienceError> {
        if let LevelCap::Capped(cap) = self.cap
            && current.level > cap
        {
            return Err(ExperienceError::LevelAboveCap { level: current.level, cap });
        }

        let current_threshold = self.threshold(current.level)?;
        match current_threshold {
            Some(threshold) if current.exp.0 >= threshold.0 => {
                return Err(ExperienceError::InvalidCurrentExp(current));
            }
            None if current.exp != CharacterExp::ZERO => {
                return Err(ExperienceError::InvalidCurrentExp(current));
            }
            _ => {}
        }

        let mut remaining = grants
            .into_iter()
            .try_fold(current.exp.0, |sum, grant| {
                sum.checked_add(grant.0).ok_or(ExperienceError::ExpOverflow)
            })?;
        let mut level = current.level;
        let mut threshold = current_threshold;
        loop {
            match threshold {
                None => {
                    return Ok(ExperienceOutcome {
                        progress: ExperienceProgress {
                            level,
                            exp: CharacterExp::ZERO,
                        },
                        unapplied_exp: CharacterExp(remaining),
                    });
                }
                Some(required) if remaining < required.0 => {
                    return Ok(ExperienceOutcome {
                        progress: ExperienceProgress {
                            level,
                            exp: CharacterExp(remaining),
                        },
                        unapplied_exp: CharacterExp::ZERO,
                    });
                }
                Some(required) => {
                    remaining -= required.0;
                    let next = level
                        .0
                        .checked_add(1)
                        .ok_or(ExperienceError::LevelOverflow(level))?;
                    level = Level(next);
                    threshold = self.threshold(level)?;
                }
            }
        }
    }

    fn threshold(&self, level: Level) -> Result<Option<LevelThreshold>, ExperienceError> {
        if self.cap == LevelCap::Capped(level) {
            return Ok(None);
        }
        self.thresholds
            .get(&level)
            .copied()
            .map(Some)
            .ok_or(ExperienceError::MissingThreshold(level))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve(rows: &[(i32, i64)], cap: LevelCap) -> ThresholdCurve {
        ThresholdCurve::new(
            rows.iter().map(|&(level, threshold)| {
                (Level::new(level).unwrap(), LevelThreshold::new(threshold).unwrap())
            }),
            cap,
        )
        .unwrap()
    }

    fn progress(level: i32, exp: i64) -> ExperienceProgress {
        ExperienceProgress {
            level: Level::new(level).unwrap(),
            exp: CharacterExp::new(exp).unwrap(),
        }
    }

    fn grant(exp: i64) -> CharacterExp {
        CharacterExp::new(exp).unwrap()
    }

    #[test]
    fn uses_current_progress_and_carries_across_every_threshold() {
        let curve = curve(&[(6, 5), (7, 9), (8, 13)], LevelCap::Uncapped);
        let current = progress(6, 2);
        for (grants, expected) in [
            (vec![], progress(6, 2)),
            (vec![grant(1)], progress(6, 3)),
            (vec![grant(3)], progress(7, 0)),
            (vec![grant(3), grant(9)], progress(8, 0)),
            (vec![grant(3), grant(12)], progress(8, 3)),
        ] {
            assert_eq!(
                curve.apply_grants(current, grants),
                Ok(ExperienceOutcome {
                    progress: expected,
                    unapplied_exp: grant(0),
                }),
            );
        }
    }

    #[test]
    fn missing_rows_never_turn_into_a_cap_even_on_exact_crossing() {
        let curve = curve(&[(6, 5)], LevelCap::Uncapped);
        let missing = Err(ExperienceError::MissingThreshold(Level::new(7).unwrap()));
        assert_eq!(curve.apply_grants(progress(7, 0), []), missing);
        assert_eq!(curve.apply_grants(progress(6, 2), [grant(3)]), missing);
        assert_eq!(
            curve.apply_grants(progress(6, 2), [grant(2), grant(8)]),
            missing,
        );
    }

    #[test]
    fn rejects_invalid_values_and_current_brackets() {
        let threshold = curve(&[(6, 5)], LevelCap::Uncapped);
        assert_eq!(Level::new(0), Err(ExperienceError::InvalidLevel(0)));
        assert_eq!(CharacterExp::new(-1), Err(ExperienceError::InvalidExp(-1)));
        assert_eq!(
            LevelThreshold::new(0),
            Err(ExperienceError::InvalidThreshold(0)),
        );
        assert_eq!(
            LevelThreshold::new(-1),
            Err(ExperienceError::InvalidThreshold(-1)),
        );
        for current in [progress(6, 5), progress(6, 6)] {
            assert_eq!(
                threshold.apply_grants(current, [grant(1)]),
                Err(ExperienceError::InvalidCurrentExp(current)),
            );
        }
    }

    #[test]
    fn reports_batch_and_level_overflow() {
        let threshold = curve(&[(6, i64::MAX)], LevelCap::Uncapped);
        assert_eq!(
            threshold.apply_grants(progress(6, 1), [grant(i64::MAX)]),
            Err(ExperienceError::ExpOverflow),
        );
        assert_eq!(
            threshold.apply_grants(progress(6, 0), [grant(i64::MAX), grant(1)]),
            Err(ExperienceError::ExpOverflow),
        );
        let last = curve(&[(i32::MAX, 1)], LevelCap::Uncapped);
        assert_eq!(
            last.apply_grants(progress(i32::MAX, 0), [grant(1)]),
            Err(ExperienceError::LevelOverflow(Level::new(i32::MAX).unwrap())),
        );
    }

    #[test]
    fn explicit_cap_reports_unapplied_exp_and_rejects_invalid_current_state() {
        let cap = Level::new(8).unwrap();
        let curve = curve(&[(6, 5), (7, 9)], LevelCap::Capped(cap));
        for (current, amount, unapplied) in [
            (progress(6, 2), 12, 0),
            (progress(6, 2), 15, 3),
            (progress(8, 0), 4, 4),
        ] {
            assert_eq!(
                curve.apply_grants(current, [grant(amount)]),
                Ok(ExperienceOutcome {
                    progress: progress(8, 0),
                    unapplied_exp: grant(unapplied),
                }),
            );
        }
        let current = progress(8, 1);
        assert_eq!(
            curve.apply_grants(current, []),
            Err(ExperienceError::InvalidCurrentExp(current)),
        );
        let current = progress(9, 0);
        assert_eq!(
            curve.apply_grants(current, []),
            Err(ExperienceError::LevelAboveCap {
                level: current.level,
                cap,
            }),
        );
    }

    #[test]
    fn rejects_empty_or_internally_gapped_input_before_any_grant() {
        assert_eq!(
            ThresholdCurve::new([], LevelCap::Uncapped).unwrap_err(),
            ExperienceError::EmptyCurve,
        );
        let threshold = LevelThreshold::new(5).unwrap();
        let row = |level| (Level::new(level).unwrap(), threshold);
        assert_eq!(
            ThresholdCurve::new([row(8), row(6)], LevelCap::Uncapped).unwrap_err(),
            ExperienceError::MissingThreshold(Level::new(7).unwrap()),
        );
        assert!(ThresholdCurve::new([row(8), row(6), row(7)], LevelCap::Uncapped).is_ok());
    }

    #[test]
    fn rejects_conflicting_threshold_rows() {
        let level = Level::new(6).unwrap();
        let threshold = LevelThreshold::new(5).unwrap();
        assert_eq!(
            ThresholdCurve::new([(level, threshold); 2], LevelCap::Uncapped).unwrap_err(),
            ExperienceError::DuplicateThreshold(level),
        );
        assert_eq!(
            ThresholdCurve::new([(level, threshold)], LevelCap::Capped(level)).unwrap_err(),
            ExperienceError::ThresholdAtOrAboveCap { level, cap: level },
        );
    }
}
