pub(crate) mod battle;
pub(crate) mod duel;
pub(crate) mod party;
pub(crate) mod phase_one_evidence;
pub(crate) mod rejoin;
pub(crate) mod town;

/// 各域保留独立的锁。跨域提交由调用方按事务顺序持有相应的 guard。
pub(crate) struct DomainState {
    pub(crate) battle: battle::BattleState,
    pub(crate) town: town::TownState,
    pub(crate) party: party::PartyState,
    pub(crate) duel: duel::DuelState,
}

impl DomainState {
    pub(crate) fn new(seed_init: u64) -> Self {
        Self {
            battle: battle::BattleState::default(),
            town: town::TownState::default(),
            party: party::PartyState::new(seed_init),
            duel: duel::DuelState::default(),
        }
    }
}
