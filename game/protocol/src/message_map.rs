use bytes::BufMut;
use prost::{DecodeError, Message};

#[derive(Clone)]
pub enum MessageType {
    None,
    GameCommonSuccessResp(super::game::CommonSuccessResp),
    GameCommonErrorResp(super::game::CommonErrorResp),
    GameLoginReq(super::game::LoginReq),
    GameLoginResp(super::game::LoginResp),
    GameRegisterReq(super::game::RegisterReq),
    GameRegisterResp(super::game::RegisterResp),
    GamePlayerInfo(super::game::PlayerInfo),
    GameCreateCharacterReq(super::game::CreateCharacterReq),
    GameCreateCharacterResp(super::game::CreateCharacterResp),
    GameFetchCharacterListReq(super::game::FetchCharacterListReq),
    GameFetchCharacterListResp(super::game::FetchCharacterListResp),
    GameSelectCharacterReq(super::game::SelectCharacterReq),
    GameSelectCharacterResp(super::game::SelectCharacterResp),
    GameReadSelectedCharacterReq(super::game::ReadSelectedCharacterReq),
    GameReadSelectedCharacterResp(super::game::ReadSelectedCharacterResp),
    GameFinishPrologueReq(super::game::FinishPrologueReq),
    GameFinishPrologueResp(super::game::FinishPrologueResp),
    GameDuelInviteReq(super::game::DuelInviteReq),
    GameDuelInviteResp(super::game::DuelInviteResp),
    GameDuelRespondReq(super::game::DuelRespondReq),
    GameDuelRespondResp(super::game::DuelRespondResp),
    GamePartyCreateReq(super::game::PartyCreateReq),
    GamePartyCreateResp(super::game::PartyCreateResp),
    GamePartyInviteReq(super::game::PartyInviteReq),
    GamePartyInviteResp(super::game::PartyInviteResp),
    GamePartyRespondReq(super::game::PartyRespondReq),
    GamePartyRespondResp(super::game::PartyRespondResp),
    GamePartyLeaveReq(super::game::PartyLeaveReq),
    GamePartyLeaveResp(super::game::PartyLeaveResp),
    GamePartyKickReq(super::game::PartyKickReq),
    GamePartyKickResp(super::game::PartyKickResp),
    GamePartyBrowseReq(super::game::PartyBrowseReq),
    GamePartyBrowseResp(super::game::PartyBrowseResp),
    GamePartyInspectReq(super::game::PartyInspectReq),
    GamePartyInspectResp(super::game::PartyInspectResp),
    GamePartyNearbyReq(super::game::PartyNearbyReq),
    GamePartyNearbyResp(super::game::PartyNearbyResp),
    GamePartyJoinReq(super::game::PartyJoinReq),
    GamePartyJoinResp(super::game::PartyJoinResp),
    GamePartyJoinRespondReq(super::game::PartyJoinRespondReq),
    GamePartyJoinRespondResp(super::game::PartyJoinRespondResp),
    GamePartyTransferCaptainReq(super::game::PartyTransferCaptainReq),
    GamePartyTransferCaptainResp(super::game::PartyTransferCaptainResp),
    GamePartyEnterDungeonReq(super::game::PartyEnterDungeonReq),
    GamePartyEnterDungeonResp(super::game::PartyEnterDungeonResp),
    GameEnterSceneReq(super::game::EnterSceneReq),
    GameEnterSceneResp(super::game::EnterSceneResp),
    GameLeaveSceneReq(super::game::LeaveSceneReq),
    GameLeaveSceneResp(super::game::LeaveSceneResp),
    GameAccountKickedPush(super::game::AccountKickedPush),
    GameBattleServerOfflinePush(super::game::BattleServerOfflinePush),
    GameTownServerOfflinePush(super::game::TownServerOfflinePush),
    GameDuelInvitePush(super::game::DuelInvitePush),
    GameDuelStartPush(super::game::DuelStartPush),
    GameDuelEndPush(super::game::DuelEndPush),
    GamePartyInvitePush(super::game::PartyInvitePush),
    GamePartyStatePush(super::game::PartyStatePush),
    GamePartyJoinRequestPush(super::game::PartyJoinRequestPush),
    GamePartyDungeonStartPush(super::game::PartyDungeonStartPush),
    GamePartyDungeonReturnPush(super::game::PartyDungeonReturnPush),
    GamePartyActionResultPush(super::game::PartyActionResultPush),
    GameFashionWearReq(super::game::FashionWearReq),
    GameFashionWearResp(super::game::FashionWearResp),
    GameSkillSlotsSyncReq(super::game::SkillSlotsSyncReq),
    GameSkillSlotsSyncResp(super::game::SkillSlotsSyncResp),
    GamePetSyncReq(super::game::PetSyncReq),
    GamePetSyncResp(super::game::PetSyncResp),
    GameProfessionChangeReq(super::game::ProfessionChangeReq),
    GameProfessionChangeResp(super::game::ProfessionChangeResp),
    GameStoryCompleteReq(super::game::StoryCompleteReq),
    GameStoryCompleteResp(super::game::StoryCompleteResp),
    GameWeaponSelectReq(super::game::WeaponSelectReq),
    GameWeaponSelectResp(super::game::WeaponSelectResp),
    GameMainlineQueryReq(super::game::MainlineQueryReq),
    GameMainlineQueryResp(super::game::MainlineQueryResp),
    GameMainlineWriteReq(super::game::MainlineWriteReq),
    GameMainlineWriteResp(super::game::MainlineWriteResp),
    BattleBattleReadyReq(super::battle::BattleReadyReq),
    BattleBattleStartPush(super::battle::BattleStartPush),
    BattleBattleInputPush(super::battle::BattleInputPush),
    BattleBattleFramesPush(super::battle::BattleFramesPush),
    BattleBattleResyncReq(super::battle::BattleResyncReq),
    BattleBattleSnapshotPush(super::battle::BattleSnapshotPush),
    BattleBattleEndPush(super::battle::BattleEndPush),
    BattleBattleLeaveReq(super::battle::BattleLeaveReq),
    BattleBattleReviveReq(super::battle::BattleReviveReq),
    TownTownMoveReport(super::town::TownMoveReport),
    TownScenePlayerEnterPush(super::town::ScenePlayerEnterPush),
    TownScenePlayerLeavePush(super::town::ScenePlayerLeavePush),
    TownScenePlayerAppearancePush(super::town::ScenePlayerAppearancePush),
    TownScenePlayerStatesPush(super::town::ScenePlayerStatesPush),
    TownTownPositionCorrectionPush(super::town::TownPositionCorrectionPush),
    TownTownPingReq(super::town::TownPingReq),
    TownTownPingResp(super::town::TownPingResp),
    BattleInternalBattleCreateReq(super::battle_internal::BattleCreateReq),
    BattleInternalBattleCreateResp(super::battle_internal::BattleCreateResp),
    BattleInternalBattleResultReq(super::battle_internal::BattleResultReq),
    BattleInternalBattleRejoinReq(super::battle_internal::BattleRejoinReq),
    BattleInternalBattleRejoinResp(super::battle_internal::BattleRejoinResp),
    BattleInternalBattleCancelReq(super::battle_internal::BattleCancelReq),
    BattleInternalBattleCancelResp(super::battle_internal::BattleCancelResp),
    BattleInternalBattleRemovePartyMemberReq(super::battle_internal::BattleRemovePartyMemberReq),
    BattleInternalBattleRemovePartyMemberResp(super::battle_internal::BattleRemovePartyMemberResp),
    TownInternalTownEnterSceneReq(super::town_internal::TownEnterSceneReq),
    TownInternalTownEnterSceneResp(super::town_internal::TownEnterSceneResp),
    TownInternalTownLeaveSceneReq(super::town_internal::TownLeaveSceneReq),
    TownInternalTownLeaveSceneResp(super::town_internal::TownLeaveSceneResp),
    TownInternalTownUpdateAppearanceReq(super::town_internal::TownUpdateAppearanceReq),
    TownInternalTownSameScenePlayersReq(super::town_internal::TownSameScenePlayersReq),
    TownInternalTownSameScenePlayersResp(super::town_internal::TownSameScenePlayersResp),
    TownInternalTownScenePlayersReq(super::town_internal::TownScenePlayersReq),
    TownInternalTownScenePlayersResp(super::town_internal::TownScenePlayersResp),
    TownInternalTownNpcPresenceReq(super::town_internal::TownNpcPresenceReq),
    TownInternalTownNpcPresenceResp(super::town_internal::TownNpcPresenceResp),
    TownInternalTownEnterStandingSceneReq(super::town_internal::TownEnterStandingSceneReq),
    TownInternalTownEnterStandingSceneResp(super::town_internal::TownEnterStandingSceneResp),
    GatewayClientServerStatusReq(super::gateway_client::ServerStatusReq),
    GatewayClientServerStatusPush(super::gateway_client::ServerStatusPush),
    GatewayClientGatewayErrorResp(super::gateway_client::GatewayErrorResp),
    GatewayClientGatewayPingReq(super::gateway_client::GatewayPingReq),
    GatewayClientGatewayPingResp(super::gateway_client::GatewayPingResp),
    GatewayInternalServerRegReq(super::gateway_internal::ServerRegReq),
    GatewayInternalServerRegResp(super::gateway_internal::ServerRegResp),
    GatewayInternalBindServiceReq(super::gateway_internal::BindServiceReq),
    GatewayInternalBindServiceResp(super::gateway_internal::BindServiceResp),
    GatewayInternalUnbindServiceReq(super::gateway_internal::UnbindServiceReq),
    GatewayInternalUnbindServiceResp(super::gateway_internal::UnbindServiceResp),
    GatewayInternalKickSessionReq(super::gateway_internal::KickSessionReq),
    GatewayInternalKickSessionRsp(super::gateway_internal::KickSessionRsp),
    GatewayInternalSessionOnlinePush(super::gateway_internal::SessionOnlinePush),
    GatewayInternalSessionOfflinePush(super::gateway_internal::SessionOfflinePush),
    GatewayInternalServerOnlinePush(super::gateway_internal::ServerOnlinePush),
    GatewayInternalServerOfflinePush(super::gateway_internal::ServerOfflinePush),
    GatewayInternalForwardToServerReq(super::gateway_internal::ForwardToServerReq),
    GatewayInternalServiceLoadReportPush(super::gateway_internal::ServiceLoadReportPush),
    GatewayInternalServerPingReq(super::gateway_internal::ServerPingReq),
    GatewayInternalServerPongResp(super::gateway_internal::ServerPongResp),
}

impl MessageType {
    pub fn is_none(&self) -> bool {
        matches!(self, MessageType::None)
    }
}

impl From<super::game::CommonSuccessResp> for MessageType {
    fn from(v: super::game::CommonSuccessResp) -> Self {
        MessageType::GameCommonSuccessResp(v)
    }
}
impl From<super::game::CommonErrorResp> for MessageType {
    fn from(v: super::game::CommonErrorResp) -> Self {
        MessageType::GameCommonErrorResp(v)
    }
}
impl From<super::game::LoginReq> for MessageType {
    fn from(v: super::game::LoginReq) -> Self {
        MessageType::GameLoginReq(v)
    }
}
impl From<super::game::LoginResp> for MessageType {
    fn from(v: super::game::LoginResp) -> Self {
        MessageType::GameLoginResp(v)
    }
}
impl From<super::game::RegisterReq> for MessageType {
    fn from(v: super::game::RegisterReq) -> Self {
        MessageType::GameRegisterReq(v)
    }
}
impl From<super::game::RegisterResp> for MessageType {
    fn from(v: super::game::RegisterResp) -> Self {
        MessageType::GameRegisterResp(v)
    }
}
impl From<super::game::PlayerInfo> for MessageType {
    fn from(v: super::game::PlayerInfo) -> Self {
        MessageType::GamePlayerInfo(v)
    }
}
impl From<super::game::CreateCharacterReq> for MessageType {
    fn from(v: super::game::CreateCharacterReq) -> Self {
        MessageType::GameCreateCharacterReq(v)
    }
}
impl From<super::game::CreateCharacterResp> for MessageType {
    fn from(v: super::game::CreateCharacterResp) -> Self {
        MessageType::GameCreateCharacterResp(v)
    }
}
impl From<super::game::FetchCharacterListReq> for MessageType {
    fn from(v: super::game::FetchCharacterListReq) -> Self {
        MessageType::GameFetchCharacterListReq(v)
    }
}
impl From<super::game::FetchCharacterListResp> for MessageType {
    fn from(v: super::game::FetchCharacterListResp) -> Self {
        MessageType::GameFetchCharacterListResp(v)
    }
}
impl From<super::game::SelectCharacterReq> for MessageType {
    fn from(v: super::game::SelectCharacterReq) -> Self {
        MessageType::GameSelectCharacterReq(v)
    }
}
impl From<super::game::SelectCharacterResp> for MessageType {
    fn from(v: super::game::SelectCharacterResp) -> Self {
        MessageType::GameSelectCharacterResp(v)
    }
}
impl From<super::game::ReadSelectedCharacterReq> for MessageType {
    fn from(v: super::game::ReadSelectedCharacterReq) -> Self {
        MessageType::GameReadSelectedCharacterReq(v)
    }
}
impl From<super::game::ReadSelectedCharacterResp> for MessageType {
    fn from(v: super::game::ReadSelectedCharacterResp) -> Self {
        MessageType::GameReadSelectedCharacterResp(v)
    }
}
impl From<super::game::FinishPrologueReq> for MessageType {
    fn from(v: super::game::FinishPrologueReq) -> Self {
        MessageType::GameFinishPrologueReq(v)
    }
}
impl From<super::game::FinishPrologueResp> for MessageType {
    fn from(v: super::game::FinishPrologueResp) -> Self {
        MessageType::GameFinishPrologueResp(v)
    }
}
impl From<super::game::DuelInviteReq> for MessageType {
    fn from(v: super::game::DuelInviteReq) -> Self {
        MessageType::GameDuelInviteReq(v)
    }
}
impl From<super::game::DuelInviteResp> for MessageType {
    fn from(v: super::game::DuelInviteResp) -> Self {
        MessageType::GameDuelInviteResp(v)
    }
}
impl From<super::game::DuelRespondReq> for MessageType {
    fn from(v: super::game::DuelRespondReq) -> Self {
        MessageType::GameDuelRespondReq(v)
    }
}
impl From<super::game::DuelRespondResp> for MessageType {
    fn from(v: super::game::DuelRespondResp) -> Self {
        MessageType::GameDuelRespondResp(v)
    }
}
impl From<super::game::PartyCreateReq> for MessageType {
    fn from(v: super::game::PartyCreateReq) -> Self {
        MessageType::GamePartyCreateReq(v)
    }
}
impl From<super::game::PartyCreateResp> for MessageType {
    fn from(v: super::game::PartyCreateResp) -> Self {
        MessageType::GamePartyCreateResp(v)
    }
}
impl From<super::game::PartyInviteReq> for MessageType {
    fn from(v: super::game::PartyInviteReq) -> Self {
        MessageType::GamePartyInviteReq(v)
    }
}
impl From<super::game::PartyInviteResp> for MessageType {
    fn from(v: super::game::PartyInviteResp) -> Self {
        MessageType::GamePartyInviteResp(v)
    }
}
impl From<super::game::PartyRespondReq> for MessageType {
    fn from(v: super::game::PartyRespondReq) -> Self {
        MessageType::GamePartyRespondReq(v)
    }
}
impl From<super::game::PartyRespondResp> for MessageType {
    fn from(v: super::game::PartyRespondResp) -> Self {
        MessageType::GamePartyRespondResp(v)
    }
}
impl From<super::game::PartyLeaveReq> for MessageType {
    fn from(v: super::game::PartyLeaveReq) -> Self {
        MessageType::GamePartyLeaveReq(v)
    }
}
impl From<super::game::PartyLeaveResp> for MessageType {
    fn from(v: super::game::PartyLeaveResp) -> Self {
        MessageType::GamePartyLeaveResp(v)
    }
}
impl From<super::game::PartyKickReq> for MessageType {
    fn from(v: super::game::PartyKickReq) -> Self {
        MessageType::GamePartyKickReq(v)
    }
}
impl From<super::game::PartyKickResp> for MessageType {
    fn from(v: super::game::PartyKickResp) -> Self {
        MessageType::GamePartyKickResp(v)
    }
}
impl From<super::game::PartyBrowseReq> for MessageType {
    fn from(v: super::game::PartyBrowseReq) -> Self {
        MessageType::GamePartyBrowseReq(v)
    }
}
impl From<super::game::PartyBrowseResp> for MessageType {
    fn from(v: super::game::PartyBrowseResp) -> Self {
        MessageType::GamePartyBrowseResp(v)
    }
}
impl From<super::game::PartyInspectReq> for MessageType {
    fn from(v: super::game::PartyInspectReq) -> Self {
        MessageType::GamePartyInspectReq(v)
    }
}
impl From<super::game::PartyInspectResp> for MessageType {
    fn from(v: super::game::PartyInspectResp) -> Self {
        MessageType::GamePartyInspectResp(v)
    }
}
impl From<super::game::PartyNearbyReq> for MessageType {
    fn from(v: super::game::PartyNearbyReq) -> Self {
        MessageType::GamePartyNearbyReq(v)
    }
}
impl From<super::game::PartyNearbyResp> for MessageType {
    fn from(v: super::game::PartyNearbyResp) -> Self {
        MessageType::GamePartyNearbyResp(v)
    }
}
impl From<super::game::PartyJoinReq> for MessageType {
    fn from(v: super::game::PartyJoinReq) -> Self {
        MessageType::GamePartyJoinReq(v)
    }
}
impl From<super::game::PartyJoinResp> for MessageType {
    fn from(v: super::game::PartyJoinResp) -> Self {
        MessageType::GamePartyJoinResp(v)
    }
}
impl From<super::game::PartyJoinRespondReq> for MessageType {
    fn from(v: super::game::PartyJoinRespondReq) -> Self {
        MessageType::GamePartyJoinRespondReq(v)
    }
}
impl From<super::game::PartyJoinRespondResp> for MessageType {
    fn from(v: super::game::PartyJoinRespondResp) -> Self {
        MessageType::GamePartyJoinRespondResp(v)
    }
}
impl From<super::game::PartyTransferCaptainReq> for MessageType {
    fn from(v: super::game::PartyTransferCaptainReq) -> Self {
        MessageType::GamePartyTransferCaptainReq(v)
    }
}
impl From<super::game::PartyTransferCaptainResp> for MessageType {
    fn from(v: super::game::PartyTransferCaptainResp) -> Self {
        MessageType::GamePartyTransferCaptainResp(v)
    }
}
impl From<super::game::PartyEnterDungeonReq> for MessageType {
    fn from(v: super::game::PartyEnterDungeonReq) -> Self {
        MessageType::GamePartyEnterDungeonReq(v)
    }
}
impl From<super::game::PartyEnterDungeonResp> for MessageType {
    fn from(v: super::game::PartyEnterDungeonResp) -> Self {
        MessageType::GamePartyEnterDungeonResp(v)
    }
}
impl From<super::game::EnterSceneReq> for MessageType {
    fn from(v: super::game::EnterSceneReq) -> Self {
        MessageType::GameEnterSceneReq(v)
    }
}
impl From<super::game::EnterSceneResp> for MessageType {
    fn from(v: super::game::EnterSceneResp) -> Self {
        MessageType::GameEnterSceneResp(v)
    }
}
impl From<super::game::LeaveSceneReq> for MessageType {
    fn from(v: super::game::LeaveSceneReq) -> Self {
        MessageType::GameLeaveSceneReq(v)
    }
}
impl From<super::game::LeaveSceneResp> for MessageType {
    fn from(v: super::game::LeaveSceneResp) -> Self {
        MessageType::GameLeaveSceneResp(v)
    }
}
impl From<super::game::AccountKickedPush> for MessageType {
    fn from(v: super::game::AccountKickedPush) -> Self {
        MessageType::GameAccountKickedPush(v)
    }
}
impl From<super::game::BattleServerOfflinePush> for MessageType {
    fn from(v: super::game::BattleServerOfflinePush) -> Self {
        MessageType::GameBattleServerOfflinePush(v)
    }
}
impl From<super::game::TownServerOfflinePush> for MessageType {
    fn from(v: super::game::TownServerOfflinePush) -> Self {
        MessageType::GameTownServerOfflinePush(v)
    }
}
impl From<super::game::DuelInvitePush> for MessageType {
    fn from(v: super::game::DuelInvitePush) -> Self {
        MessageType::GameDuelInvitePush(v)
    }
}
impl From<super::game::DuelStartPush> for MessageType {
    fn from(v: super::game::DuelStartPush) -> Self {
        MessageType::GameDuelStartPush(v)
    }
}
impl From<super::game::DuelEndPush> for MessageType {
    fn from(v: super::game::DuelEndPush) -> Self {
        MessageType::GameDuelEndPush(v)
    }
}
impl From<super::game::PartyInvitePush> for MessageType {
    fn from(v: super::game::PartyInvitePush) -> Self {
        MessageType::GamePartyInvitePush(v)
    }
}
impl From<super::game::PartyStatePush> for MessageType {
    fn from(v: super::game::PartyStatePush) -> Self {
        MessageType::GamePartyStatePush(v)
    }
}
impl From<super::game::PartyJoinRequestPush> for MessageType {
    fn from(v: super::game::PartyJoinRequestPush) -> Self {
        MessageType::GamePartyJoinRequestPush(v)
    }
}
impl From<super::game::PartyDungeonStartPush> for MessageType {
    fn from(v: super::game::PartyDungeonStartPush) -> Self {
        MessageType::GamePartyDungeonStartPush(v)
    }
}
impl From<super::game::PartyDungeonReturnPush> for MessageType {
    fn from(v: super::game::PartyDungeonReturnPush) -> Self {
        MessageType::GamePartyDungeonReturnPush(v)
    }
}
impl From<super::game::PartyActionResultPush> for MessageType {
    fn from(v: super::game::PartyActionResultPush) -> Self {
        MessageType::GamePartyActionResultPush(v)
    }
}
impl From<super::game::FashionWearReq> for MessageType {
    fn from(v: super::game::FashionWearReq) -> Self {
        MessageType::GameFashionWearReq(v)
    }
}
impl From<super::game::FashionWearResp> for MessageType {
    fn from(v: super::game::FashionWearResp) -> Self {
        MessageType::GameFashionWearResp(v)
    }
}
impl From<super::game::SkillSlotsSyncReq> for MessageType {
    fn from(v: super::game::SkillSlotsSyncReq) -> Self {
        MessageType::GameSkillSlotsSyncReq(v)
    }
}
impl From<super::game::SkillSlotsSyncResp> for MessageType {
    fn from(v: super::game::SkillSlotsSyncResp) -> Self {
        MessageType::GameSkillSlotsSyncResp(v)
    }
}
impl From<super::game::PetSyncReq> for MessageType {
    fn from(v: super::game::PetSyncReq) -> Self {
        MessageType::GamePetSyncReq(v)
    }
}
impl From<super::game::PetSyncResp> for MessageType {
    fn from(v: super::game::PetSyncResp) -> Self {
        MessageType::GamePetSyncResp(v)
    }
}
impl From<super::game::ProfessionChangeReq> for MessageType {
    fn from(v: super::game::ProfessionChangeReq) -> Self {
        MessageType::GameProfessionChangeReq(v)
    }
}
impl From<super::game::ProfessionChangeResp> for MessageType {
    fn from(v: super::game::ProfessionChangeResp) -> Self {
        MessageType::GameProfessionChangeResp(v)
    }
}
impl From<super::game::StoryCompleteReq> for MessageType {
    fn from(v: super::game::StoryCompleteReq) -> Self {
        MessageType::GameStoryCompleteReq(v)
    }
}
impl From<super::game::StoryCompleteResp> for MessageType {
    fn from(v: super::game::StoryCompleteResp) -> Self {
        MessageType::GameStoryCompleteResp(v)
    }
}
impl From<super::game::WeaponSelectReq> for MessageType {
    fn from(v: super::game::WeaponSelectReq) -> Self {
        MessageType::GameWeaponSelectReq(v)
    }
}
impl From<super::game::WeaponSelectResp> for MessageType {
    fn from(v: super::game::WeaponSelectResp) -> Self {
        MessageType::GameWeaponSelectResp(v)
    }
}
impl From<super::game::MainlineQueryReq> for MessageType {
    fn from(v: super::game::MainlineQueryReq) -> Self {
        MessageType::GameMainlineQueryReq(v)
    }
}
impl From<super::game::MainlineQueryResp> for MessageType {
    fn from(v: super::game::MainlineQueryResp) -> Self {
        MessageType::GameMainlineQueryResp(v)
    }
}
impl From<super::game::MainlineWriteReq> for MessageType {
    fn from(v: super::game::MainlineWriteReq) -> Self {
        MessageType::GameMainlineWriteReq(v)
    }
}
impl From<super::game::MainlineWriteResp> for MessageType {
    fn from(v: super::game::MainlineWriteResp) -> Self {
        MessageType::GameMainlineWriteResp(v)
    }
}
impl From<super::battle::BattleReadyReq> for MessageType {
    fn from(v: super::battle::BattleReadyReq) -> Self {
        MessageType::BattleBattleReadyReq(v)
    }
}
impl From<super::battle::BattleStartPush> for MessageType {
    fn from(v: super::battle::BattleStartPush) -> Self {
        MessageType::BattleBattleStartPush(v)
    }
}
impl From<super::battle::BattleInputPush> for MessageType {
    fn from(v: super::battle::BattleInputPush) -> Self {
        MessageType::BattleBattleInputPush(v)
    }
}
impl From<super::battle::BattleFramesPush> for MessageType {
    fn from(v: super::battle::BattleFramesPush) -> Self {
        MessageType::BattleBattleFramesPush(v)
    }
}
impl From<super::battle::BattleResyncReq> for MessageType {
    fn from(v: super::battle::BattleResyncReq) -> Self {
        MessageType::BattleBattleResyncReq(v)
    }
}
impl From<super::battle::BattleSnapshotPush> for MessageType {
    fn from(v: super::battle::BattleSnapshotPush) -> Self {
        MessageType::BattleBattleSnapshotPush(v)
    }
}
impl From<super::battle::BattleEndPush> for MessageType {
    fn from(v: super::battle::BattleEndPush) -> Self {
        MessageType::BattleBattleEndPush(v)
    }
}
impl From<super::battle::BattleLeaveReq> for MessageType {
    fn from(v: super::battle::BattleLeaveReq) -> Self {
        MessageType::BattleBattleLeaveReq(v)
    }
}
impl From<super::battle::BattleReviveReq> for MessageType {
    fn from(v: super::battle::BattleReviveReq) -> Self {
        MessageType::BattleBattleReviveReq(v)
    }
}
impl From<super::town::TownMoveReport> for MessageType {
    fn from(v: super::town::TownMoveReport) -> Self {
        MessageType::TownTownMoveReport(v)
    }
}
impl From<super::town::ScenePlayerEnterPush> for MessageType {
    fn from(v: super::town::ScenePlayerEnterPush) -> Self {
        MessageType::TownScenePlayerEnterPush(v)
    }
}
impl From<super::town::ScenePlayerLeavePush> for MessageType {
    fn from(v: super::town::ScenePlayerLeavePush) -> Self {
        MessageType::TownScenePlayerLeavePush(v)
    }
}
impl From<super::town::ScenePlayerAppearancePush> for MessageType {
    fn from(v: super::town::ScenePlayerAppearancePush) -> Self {
        MessageType::TownScenePlayerAppearancePush(v)
    }
}
impl From<super::town::ScenePlayerStatesPush> for MessageType {
    fn from(v: super::town::ScenePlayerStatesPush) -> Self {
        MessageType::TownScenePlayerStatesPush(v)
    }
}
impl From<super::town::TownPositionCorrectionPush> for MessageType {
    fn from(v: super::town::TownPositionCorrectionPush) -> Self {
        MessageType::TownTownPositionCorrectionPush(v)
    }
}
impl From<super::town::TownPingReq> for MessageType {
    fn from(v: super::town::TownPingReq) -> Self {
        MessageType::TownTownPingReq(v)
    }
}
impl From<super::town::TownPingResp> for MessageType {
    fn from(v: super::town::TownPingResp) -> Self {
        MessageType::TownTownPingResp(v)
    }
}
impl From<super::battle_internal::BattleCreateReq> for MessageType {
    fn from(v: super::battle_internal::BattleCreateReq) -> Self {
        MessageType::BattleInternalBattleCreateReq(v)
    }
}
impl From<super::battle_internal::BattleCreateResp> for MessageType {
    fn from(v: super::battle_internal::BattleCreateResp) -> Self {
        MessageType::BattleInternalBattleCreateResp(v)
    }
}
impl From<super::battle_internal::BattleResultReq> for MessageType {
    fn from(v: super::battle_internal::BattleResultReq) -> Self {
        MessageType::BattleInternalBattleResultReq(v)
    }
}
impl From<super::battle_internal::BattleRejoinReq> for MessageType {
    fn from(v: super::battle_internal::BattleRejoinReq) -> Self {
        MessageType::BattleInternalBattleRejoinReq(v)
    }
}
impl From<super::battle_internal::BattleRejoinResp> for MessageType {
    fn from(v: super::battle_internal::BattleRejoinResp) -> Self {
        MessageType::BattleInternalBattleRejoinResp(v)
    }
}
impl From<super::battle_internal::BattleCancelReq> for MessageType {
    fn from(v: super::battle_internal::BattleCancelReq) -> Self {
        MessageType::BattleInternalBattleCancelReq(v)
    }
}
impl From<super::battle_internal::BattleCancelResp> for MessageType {
    fn from(v: super::battle_internal::BattleCancelResp) -> Self {
        MessageType::BattleInternalBattleCancelResp(v)
    }
}
impl From<super::battle_internal::BattleRemovePartyMemberReq> for MessageType {
    fn from(v: super::battle_internal::BattleRemovePartyMemberReq) -> Self {
        MessageType::BattleInternalBattleRemovePartyMemberReq(v)
    }
}
impl From<super::battle_internal::BattleRemovePartyMemberResp> for MessageType {
    fn from(v: super::battle_internal::BattleRemovePartyMemberResp) -> Self {
        MessageType::BattleInternalBattleRemovePartyMemberResp(v)
    }
}
impl From<super::town_internal::TownEnterSceneReq> for MessageType {
    fn from(v: super::town_internal::TownEnterSceneReq) -> Self {
        MessageType::TownInternalTownEnterSceneReq(v)
    }
}
impl From<super::town_internal::TownEnterSceneResp> for MessageType {
    fn from(v: super::town_internal::TownEnterSceneResp) -> Self {
        MessageType::TownInternalTownEnterSceneResp(v)
    }
}
impl From<super::town_internal::TownLeaveSceneReq> for MessageType {
    fn from(v: super::town_internal::TownLeaveSceneReq) -> Self {
        MessageType::TownInternalTownLeaveSceneReq(v)
    }
}
impl From<super::town_internal::TownLeaveSceneResp> for MessageType {
    fn from(v: super::town_internal::TownLeaveSceneResp) -> Self {
        MessageType::TownInternalTownLeaveSceneResp(v)
    }
}
impl From<super::town_internal::TownUpdateAppearanceReq> for MessageType {
    fn from(v: super::town_internal::TownUpdateAppearanceReq) -> Self {
        MessageType::TownInternalTownUpdateAppearanceReq(v)
    }
}
impl From<super::town_internal::TownSameScenePlayersReq> for MessageType {
    fn from(v: super::town_internal::TownSameScenePlayersReq) -> Self {
        MessageType::TownInternalTownSameScenePlayersReq(v)
    }
}
impl From<super::town_internal::TownSameScenePlayersResp> for MessageType {
    fn from(v: super::town_internal::TownSameScenePlayersResp) -> Self {
        MessageType::TownInternalTownSameScenePlayersResp(v)
    }
}
impl From<super::town_internal::TownScenePlayersReq> for MessageType {
    fn from(v: super::town_internal::TownScenePlayersReq) -> Self {
        MessageType::TownInternalTownScenePlayersReq(v)
    }
}
impl From<super::town_internal::TownScenePlayersResp> for MessageType {
    fn from(v: super::town_internal::TownScenePlayersResp) -> Self {
        MessageType::TownInternalTownScenePlayersResp(v)
    }
}
impl From<super::town_internal::TownNpcPresenceReq> for MessageType {
    fn from(v: super::town_internal::TownNpcPresenceReq) -> Self {
        MessageType::TownInternalTownNpcPresenceReq(v)
    }
}
impl From<super::town_internal::TownNpcPresenceResp> for MessageType {
    fn from(v: super::town_internal::TownNpcPresenceResp) -> Self {
        MessageType::TownInternalTownNpcPresenceResp(v)
    }
}
impl From<super::town_internal::TownEnterStandingSceneReq> for MessageType {
    fn from(v: super::town_internal::TownEnterStandingSceneReq) -> Self {
        MessageType::TownInternalTownEnterStandingSceneReq(v)
    }
}
impl From<super::town_internal::TownEnterStandingSceneResp> for MessageType {
    fn from(v: super::town_internal::TownEnterStandingSceneResp) -> Self {
        MessageType::TownInternalTownEnterStandingSceneResp(v)
    }
}
impl From<super::gateway_client::ServerStatusReq> for MessageType {
    fn from(v: super::gateway_client::ServerStatusReq) -> Self {
        MessageType::GatewayClientServerStatusReq(v)
    }
}
impl From<super::gateway_client::ServerStatusPush> for MessageType {
    fn from(v: super::gateway_client::ServerStatusPush) -> Self {
        MessageType::GatewayClientServerStatusPush(v)
    }
}
impl From<super::gateway_client::GatewayErrorResp> for MessageType {
    fn from(v: super::gateway_client::GatewayErrorResp) -> Self {
        MessageType::GatewayClientGatewayErrorResp(v)
    }
}
impl From<super::gateway_client::GatewayPingReq> for MessageType {
    fn from(v: super::gateway_client::GatewayPingReq) -> Self {
        MessageType::GatewayClientGatewayPingReq(v)
    }
}
impl From<super::gateway_client::GatewayPingResp> for MessageType {
    fn from(v: super::gateway_client::GatewayPingResp) -> Self {
        MessageType::GatewayClientGatewayPingResp(v)
    }
}
impl From<super::gateway_internal::ServerRegReq> for MessageType {
    fn from(v: super::gateway_internal::ServerRegReq) -> Self {
        MessageType::GatewayInternalServerRegReq(v)
    }
}
impl From<super::gateway_internal::ServerRegResp> for MessageType {
    fn from(v: super::gateway_internal::ServerRegResp) -> Self {
        MessageType::GatewayInternalServerRegResp(v)
    }
}
impl From<super::gateway_internal::BindServiceReq> for MessageType {
    fn from(v: super::gateway_internal::BindServiceReq) -> Self {
        MessageType::GatewayInternalBindServiceReq(v)
    }
}
impl From<super::gateway_internal::BindServiceResp> for MessageType {
    fn from(v: super::gateway_internal::BindServiceResp) -> Self {
        MessageType::GatewayInternalBindServiceResp(v)
    }
}
impl From<super::gateway_internal::UnbindServiceReq> for MessageType {
    fn from(v: super::gateway_internal::UnbindServiceReq) -> Self {
        MessageType::GatewayInternalUnbindServiceReq(v)
    }
}
impl From<super::gateway_internal::UnbindServiceResp> for MessageType {
    fn from(v: super::gateway_internal::UnbindServiceResp) -> Self {
        MessageType::GatewayInternalUnbindServiceResp(v)
    }
}
impl From<super::gateway_internal::KickSessionReq> for MessageType {
    fn from(v: super::gateway_internal::KickSessionReq) -> Self {
        MessageType::GatewayInternalKickSessionReq(v)
    }
}
impl From<super::gateway_internal::KickSessionRsp> for MessageType {
    fn from(v: super::gateway_internal::KickSessionRsp) -> Self {
        MessageType::GatewayInternalKickSessionRsp(v)
    }
}
impl From<super::gateway_internal::SessionOnlinePush> for MessageType {
    fn from(v: super::gateway_internal::SessionOnlinePush) -> Self {
        MessageType::GatewayInternalSessionOnlinePush(v)
    }
}
impl From<super::gateway_internal::SessionOfflinePush> for MessageType {
    fn from(v: super::gateway_internal::SessionOfflinePush) -> Self {
        MessageType::GatewayInternalSessionOfflinePush(v)
    }
}
impl From<super::gateway_internal::ServerOnlinePush> for MessageType {
    fn from(v: super::gateway_internal::ServerOnlinePush) -> Self {
        MessageType::GatewayInternalServerOnlinePush(v)
    }
}
impl From<super::gateway_internal::ServerOfflinePush> for MessageType {
    fn from(v: super::gateway_internal::ServerOfflinePush) -> Self {
        MessageType::GatewayInternalServerOfflinePush(v)
    }
}
impl From<super::gateway_internal::ForwardToServerReq> for MessageType {
    fn from(v: super::gateway_internal::ForwardToServerReq) -> Self {
        MessageType::GatewayInternalForwardToServerReq(v)
    }
}
impl From<super::gateway_internal::ServiceLoadReportPush> for MessageType {
    fn from(v: super::gateway_internal::ServiceLoadReportPush) -> Self {
        MessageType::GatewayInternalServiceLoadReportPush(v)
    }
}
impl From<super::gateway_internal::ServerPingReq> for MessageType {
    fn from(v: super::gateway_internal::ServerPingReq) -> Self {
        MessageType::GatewayInternalServerPingReq(v)
    }
}
impl From<super::gateway_internal::ServerPongResp> for MessageType {
    fn from(v: super::gateway_internal::ServerPongResp) -> Self {
        MessageType::GatewayInternalServerPongResp(v)
    }
}

pub fn get_message_id(message: &MessageType) -> Option<u32> {
    match message {
        MessageType::GameCommonSuccessResp(_) => Some(900u32),
        MessageType::GameCommonErrorResp(_) => Some(901u32),
        MessageType::GameLoginReq(_) => Some(1000u32),
        MessageType::GameLoginResp(_) => Some(1001u32),
        MessageType::GameRegisterReq(_) => Some(1002u32),
        MessageType::GameRegisterResp(_) => Some(1003u32),
        MessageType::GamePlayerInfo(_) => Some(1100u32),
        MessageType::GameCreateCharacterReq(_) => Some(1200u32),
        MessageType::GameCreateCharacterResp(_) => Some(1201u32),
        MessageType::GameFetchCharacterListReq(_) => Some(1202u32),
        MessageType::GameFetchCharacterListResp(_) => Some(1203u32),
        MessageType::GameSelectCharacterReq(_) => Some(1204u32),
        MessageType::GameSelectCharacterResp(_) => Some(1205u32),
        MessageType::GameReadSelectedCharacterReq(_) => Some(1206u32),
        MessageType::GameReadSelectedCharacterResp(_) => Some(1207u32),
        MessageType::GameFinishPrologueReq(_) => Some(1208u32),
        MessageType::GameFinishPrologueResp(_) => Some(1209u32),
        MessageType::GameDuelInviteReq(_) => Some(1304u32),
        MessageType::GameDuelInviteResp(_) => Some(1305u32),
        MessageType::GameDuelRespondReq(_) => Some(1306u32),
        MessageType::GameDuelRespondResp(_) => Some(1307u32),
        MessageType::GamePartyCreateReq(_) => Some(1320u32),
        MessageType::GamePartyCreateResp(_) => Some(1321u32),
        MessageType::GamePartyInviteReq(_) => Some(1322u32),
        MessageType::GamePartyInviteResp(_) => Some(1323u32),
        MessageType::GamePartyRespondReq(_) => Some(1324u32),
        MessageType::GamePartyRespondResp(_) => Some(1325u32),
        MessageType::GamePartyLeaveReq(_) => Some(1326u32),
        MessageType::GamePartyLeaveResp(_) => Some(1327u32),
        MessageType::GamePartyKickReq(_) => Some(1328u32),
        MessageType::GamePartyKickResp(_) => Some(1329u32),
        MessageType::GamePartyBrowseReq(_) => Some(1330u32),
        MessageType::GamePartyBrowseResp(_) => Some(1331u32),
        MessageType::GamePartyInspectReq(_) => Some(1332u32),
        MessageType::GamePartyInspectResp(_) => Some(1333u32),
        MessageType::GamePartyNearbyReq(_) => Some(1334u32),
        MessageType::GamePartyNearbyResp(_) => Some(1335u32),
        MessageType::GamePartyJoinReq(_) => Some(1336u32),
        MessageType::GamePartyJoinResp(_) => Some(1337u32),
        MessageType::GamePartyJoinRespondReq(_) => Some(1338u32),
        MessageType::GamePartyJoinRespondResp(_) => Some(1339u32),
        MessageType::GamePartyTransferCaptainReq(_) => Some(1340u32),
        MessageType::GamePartyTransferCaptainResp(_) => Some(1341u32),
        MessageType::GamePartyEnterDungeonReq(_) => Some(1342u32),
        MessageType::GamePartyEnterDungeonResp(_) => Some(1343u32),
        MessageType::GameEnterSceneReq(_) => Some(1302u32),
        MessageType::GameEnterSceneResp(_) => Some(1303u32),
        MessageType::GameLeaveSceneReq(_) => Some(1308u32),
        MessageType::GameLeaveSceneResp(_) => Some(1309u32),
        MessageType::GameAccountKickedPush(_) => Some(1400u32),
        MessageType::GameBattleServerOfflinePush(_) => Some(1401u32),
        MessageType::GameTownServerOfflinePush(_) => Some(1402u32),
        MessageType::GameDuelInvitePush(_) => Some(1410u32),
        MessageType::GameDuelStartPush(_) => Some(1411u32),
        MessageType::GameDuelEndPush(_) => Some(1412u32),
        MessageType::GamePartyInvitePush(_) => Some(1420u32),
        MessageType::GamePartyStatePush(_) => Some(1421u32),
        MessageType::GamePartyJoinRequestPush(_) => Some(1422u32),
        MessageType::GamePartyDungeonStartPush(_) => Some(1423u32),
        MessageType::GamePartyDungeonReturnPush(_) => Some(1424u32),
        MessageType::GamePartyActionResultPush(_) => Some(1425u32),
        MessageType::GameFashionWearReq(_) => Some(1500u32),
        MessageType::GameFashionWearResp(_) => Some(1501u32),
        MessageType::GameSkillSlotsSyncReq(_) => Some(1504u32),
        MessageType::GameSkillSlotsSyncResp(_) => Some(1505u32),
        MessageType::GamePetSyncReq(_) => Some(1506u32),
        MessageType::GamePetSyncResp(_) => Some(1507u32),
        MessageType::GameProfessionChangeReq(_) => Some(1508u32),
        MessageType::GameProfessionChangeResp(_) => Some(1509u32),
        MessageType::GameStoryCompleteReq(_) => Some(1512u32),
        MessageType::GameStoryCompleteResp(_) => Some(1513u32),
        MessageType::GameWeaponSelectReq(_) => Some(1516u32),
        MessageType::GameWeaponSelectResp(_) => Some(1517u32),
        MessageType::GameMainlineQueryReq(_) => Some(1520u32),
        MessageType::GameMainlineQueryResp(_) => Some(1521u32),
        MessageType::GameMainlineWriteReq(_) => Some(1522u32),
        MessageType::GameMainlineWriteResp(_) => Some(1523u32),
        MessageType::BattleBattleReadyReq(_) => Some(20010u32),
        MessageType::BattleBattleStartPush(_) => Some(20011u32),
        MessageType::BattleBattleInputPush(_) => Some(20012u32),
        MessageType::BattleBattleFramesPush(_) => Some(20013u32),
        MessageType::BattleBattleResyncReq(_) => Some(20014u32),
        MessageType::BattleBattleSnapshotPush(_) => Some(20015u32),
        MessageType::BattleBattleEndPush(_) => Some(20016u32),
        MessageType::BattleBattleLeaveReq(_) => Some(20017u32),
        MessageType::BattleBattleReviveReq(_) => Some(20018u32),
        MessageType::TownTownMoveReport(_) => Some(30000u32),
        MessageType::TownScenePlayerEnterPush(_) => Some(30001u32),
        MessageType::TownScenePlayerLeavePush(_) => Some(30002u32),
        MessageType::TownScenePlayerAppearancePush(_) => Some(30003u32),
        MessageType::TownScenePlayerStatesPush(_) => Some(30004u32),
        MessageType::TownTownPositionCorrectionPush(_) => Some(30005u32),
        MessageType::TownTownPingReq(_) => Some(30006u32),
        MessageType::TownTownPingResp(_) => Some(30007u32),
        MessageType::BattleInternalBattleCreateReq(_) => Some(60000u32),
        MessageType::BattleInternalBattleCreateResp(_) => Some(60001u32),
        MessageType::BattleInternalBattleResultReq(_) => Some(60002u32),
        MessageType::BattleInternalBattleRejoinReq(_) => Some(60003u32),
        MessageType::BattleInternalBattleRejoinResp(_) => Some(60004u32),
        MessageType::BattleInternalBattleCancelReq(_) => Some(60005u32),
        MessageType::BattleInternalBattleCancelResp(_) => Some(60006u32),
        MessageType::BattleInternalBattleRemovePartyMemberReq(_) => Some(60007u32),
        MessageType::BattleInternalBattleRemovePartyMemberResp(_) => Some(60008u32),
        MessageType::TownInternalTownEnterSceneReq(_) => Some(61000u32),
        MessageType::TownInternalTownEnterSceneResp(_) => Some(61001u32),
        MessageType::TownInternalTownLeaveSceneReq(_) => Some(61002u32),
        MessageType::TownInternalTownLeaveSceneResp(_) => Some(61003u32),
        MessageType::TownInternalTownUpdateAppearanceReq(_) => Some(61004u32),
        MessageType::TownInternalTownSameScenePlayersReq(_) => Some(61010u32),
        MessageType::TownInternalTownSameScenePlayersResp(_) => Some(61011u32),
        MessageType::TownInternalTownScenePlayersReq(_) => Some(61012u32),
        MessageType::TownInternalTownScenePlayersResp(_) => Some(61013u32),
        MessageType::TownInternalTownNpcPresenceReq(_) => Some(61014u32),
        MessageType::TownInternalTownNpcPresenceResp(_) => Some(61015u32),
        MessageType::TownInternalTownEnterStandingSceneReq(_) => Some(61016u32),
        MessageType::TownInternalTownEnterStandingSceneResp(_) => Some(61017u32),
        MessageType::GatewayClientServerStatusReq(_) => Some(1u32),
        MessageType::GatewayClientServerStatusPush(_) => Some(2u32),
        MessageType::GatewayClientGatewayErrorResp(_) => Some(3u32),
        MessageType::GatewayClientGatewayPingReq(_) => Some(4u32),
        MessageType::GatewayClientGatewayPingResp(_) => Some(5u32),
        MessageType::GatewayInternalServerRegReq(_) => Some(100u32),
        MessageType::GatewayInternalServerRegResp(_) => Some(101u32),
        MessageType::GatewayInternalBindServiceReq(_) => Some(102u32),
        MessageType::GatewayInternalBindServiceResp(_) => Some(103u32),
        MessageType::GatewayInternalUnbindServiceReq(_) => Some(104u32),
        MessageType::GatewayInternalUnbindServiceResp(_) => Some(105u32),
        MessageType::GatewayInternalKickSessionReq(_) => Some(106u32),
        MessageType::GatewayInternalKickSessionRsp(_) => Some(107u32),
        MessageType::GatewayInternalSessionOnlinePush(_) => Some(108u32),
        MessageType::GatewayInternalSessionOfflinePush(_) => Some(109u32),
        MessageType::GatewayInternalServerOnlinePush(_) => Some(110u32),
        MessageType::GatewayInternalServerOfflinePush(_) => Some(111u32),
        MessageType::GatewayInternalForwardToServerReq(_) => Some(112u32),
        MessageType::GatewayInternalServiceLoadReportPush(_) => Some(113u32),
        MessageType::GatewayInternalServerPingReq(_) => Some(114u32),
        MessageType::GatewayInternalServerPongResp(_) => Some(115u32),
        _ => None,
    }
}

pub fn decode_message(message_id: u32, bytes: &[u8]) -> Result<MessageType, DecodeError> {
    match message_id {
        900u32 => match super::game::CommonSuccessResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameCommonSuccessResp(message)),
            Err(err) => Err(err),
        },
        901u32 => match super::game::CommonErrorResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameCommonErrorResp(message)),
            Err(err) => Err(err),
        },
        1000u32 => match super::game::LoginReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameLoginReq(message)),
            Err(err) => Err(err),
        },
        1001u32 => match super::game::LoginResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameLoginResp(message)),
            Err(err) => Err(err),
        },
        1002u32 => match super::game::RegisterReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameRegisterReq(message)),
            Err(err) => Err(err),
        },
        1003u32 => match super::game::RegisterResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameRegisterResp(message)),
            Err(err) => Err(err),
        },
        1100u32 => match super::game::PlayerInfo::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePlayerInfo(message)),
            Err(err) => Err(err),
        },
        1200u32 => match super::game::CreateCharacterReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameCreateCharacterReq(message)),
            Err(err) => Err(err),
        },
        1201u32 => match super::game::CreateCharacterResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameCreateCharacterResp(message)),
            Err(err) => Err(err),
        },
        1202u32 => match super::game::FetchCharacterListReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameFetchCharacterListReq(message)),
            Err(err) => Err(err),
        },
        1203u32 => match super::game::FetchCharacterListResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameFetchCharacterListResp(message)),
            Err(err) => Err(err),
        },
        1204u32 => match super::game::SelectCharacterReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameSelectCharacterReq(message)),
            Err(err) => Err(err),
        },
        1205u32 => match super::game::SelectCharacterResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameSelectCharacterResp(message)),
            Err(err) => Err(err),
        },
        1206u32 => match super::game::ReadSelectedCharacterReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameReadSelectedCharacterReq(message)),
            Err(err) => Err(err),
        },
        1207u32 => match super::game::ReadSelectedCharacterResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameReadSelectedCharacterResp(message)),
            Err(err) => Err(err),
        },
        1208u32 => match super::game::FinishPrologueReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameFinishPrologueReq(message)),
            Err(err) => Err(err),
        },
        1209u32 => match super::game::FinishPrologueResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameFinishPrologueResp(message)),
            Err(err) => Err(err),
        },
        1304u32 => match super::game::DuelInviteReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameDuelInviteReq(message)),
            Err(err) => Err(err),
        },
        1305u32 => match super::game::DuelInviteResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameDuelInviteResp(message)),
            Err(err) => Err(err),
        },
        1306u32 => match super::game::DuelRespondReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameDuelRespondReq(message)),
            Err(err) => Err(err),
        },
        1307u32 => match super::game::DuelRespondResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameDuelRespondResp(message)),
            Err(err) => Err(err),
        },
        1320u32 => match super::game::PartyCreateReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyCreateReq(message)),
            Err(err) => Err(err),
        },
        1321u32 => match super::game::PartyCreateResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyCreateResp(message)),
            Err(err) => Err(err),
        },
        1322u32 => match super::game::PartyInviteReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyInviteReq(message)),
            Err(err) => Err(err),
        },
        1323u32 => match super::game::PartyInviteResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyInviteResp(message)),
            Err(err) => Err(err),
        },
        1324u32 => match super::game::PartyRespondReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyRespondReq(message)),
            Err(err) => Err(err),
        },
        1325u32 => match super::game::PartyRespondResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyRespondResp(message)),
            Err(err) => Err(err),
        },
        1326u32 => match super::game::PartyLeaveReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyLeaveReq(message)),
            Err(err) => Err(err),
        },
        1327u32 => match super::game::PartyLeaveResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyLeaveResp(message)),
            Err(err) => Err(err),
        },
        1328u32 => match super::game::PartyKickReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyKickReq(message)),
            Err(err) => Err(err),
        },
        1329u32 => match super::game::PartyKickResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyKickResp(message)),
            Err(err) => Err(err),
        },
        1330u32 => match super::game::PartyBrowseReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyBrowseReq(message)),
            Err(err) => Err(err),
        },
        1331u32 => match super::game::PartyBrowseResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyBrowseResp(message)),
            Err(err) => Err(err),
        },
        1332u32 => match super::game::PartyInspectReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyInspectReq(message)),
            Err(err) => Err(err),
        },
        1333u32 => match super::game::PartyInspectResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyInspectResp(message)),
            Err(err) => Err(err),
        },
        1334u32 => match super::game::PartyNearbyReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyNearbyReq(message)),
            Err(err) => Err(err),
        },
        1335u32 => match super::game::PartyNearbyResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyNearbyResp(message)),
            Err(err) => Err(err),
        },
        1336u32 => match super::game::PartyJoinReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyJoinReq(message)),
            Err(err) => Err(err),
        },
        1337u32 => match super::game::PartyJoinResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyJoinResp(message)),
            Err(err) => Err(err),
        },
        1338u32 => match super::game::PartyJoinRespondReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyJoinRespondReq(message)),
            Err(err) => Err(err),
        },
        1339u32 => match super::game::PartyJoinRespondResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyJoinRespondResp(message)),
            Err(err) => Err(err),
        },
        1340u32 => match super::game::PartyTransferCaptainReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyTransferCaptainReq(message)),
            Err(err) => Err(err),
        },
        1341u32 => match super::game::PartyTransferCaptainResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyTransferCaptainResp(message)),
            Err(err) => Err(err),
        },
        1342u32 => match super::game::PartyEnterDungeonReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyEnterDungeonReq(message)),
            Err(err) => Err(err),
        },
        1343u32 => match super::game::PartyEnterDungeonResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyEnterDungeonResp(message)),
            Err(err) => Err(err),
        },
        1302u32 => match super::game::EnterSceneReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameEnterSceneReq(message)),
            Err(err) => Err(err),
        },
        1303u32 => match super::game::EnterSceneResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameEnterSceneResp(message)),
            Err(err) => Err(err),
        },
        1308u32 => match super::game::LeaveSceneReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameLeaveSceneReq(message)),
            Err(err) => Err(err),
        },
        1309u32 => match super::game::LeaveSceneResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameLeaveSceneResp(message)),
            Err(err) => Err(err),
        },
        1400u32 => match super::game::AccountKickedPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GameAccountKickedPush(message)),
            Err(err) => Err(err),
        },
        1401u32 => match super::game::BattleServerOfflinePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GameBattleServerOfflinePush(message)),
            Err(err) => Err(err),
        },
        1402u32 => match super::game::TownServerOfflinePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GameTownServerOfflinePush(message)),
            Err(err) => Err(err),
        },
        1410u32 => match super::game::DuelInvitePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GameDuelInvitePush(message)),
            Err(err) => Err(err),
        },
        1411u32 => match super::game::DuelStartPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GameDuelStartPush(message)),
            Err(err) => Err(err),
        },
        1412u32 => match super::game::DuelEndPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GameDuelEndPush(message)),
            Err(err) => Err(err),
        },
        1420u32 => match super::game::PartyInvitePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyInvitePush(message)),
            Err(err) => Err(err),
        },
        1421u32 => match super::game::PartyStatePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyStatePush(message)),
            Err(err) => Err(err),
        },
        1422u32 => match super::game::PartyJoinRequestPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyJoinRequestPush(message)),
            Err(err) => Err(err),
        },
        1423u32 => match super::game::PartyDungeonStartPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyDungeonStartPush(message)),
            Err(err) => Err(err),
        },
        1424u32 => match super::game::PartyDungeonReturnPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyDungeonReturnPush(message)),
            Err(err) => Err(err),
        },
        1425u32 => match super::game::PartyActionResultPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePartyActionResultPush(message)),
            Err(err) => Err(err),
        },
        1500u32 => match super::game::FashionWearReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameFashionWearReq(message)),
            Err(err) => Err(err),
        },
        1501u32 => match super::game::FashionWearResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameFashionWearResp(message)),
            Err(err) => Err(err),
        },
        1504u32 => match super::game::SkillSlotsSyncReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameSkillSlotsSyncReq(message)),
            Err(err) => Err(err),
        },
        1505u32 => match super::game::SkillSlotsSyncResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameSkillSlotsSyncResp(message)),
            Err(err) => Err(err),
        },
        1506u32 => match super::game::PetSyncReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePetSyncReq(message)),
            Err(err) => Err(err),
        },
        1507u32 => match super::game::PetSyncResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GamePetSyncResp(message)),
            Err(err) => Err(err),
        },
        1508u32 => match super::game::ProfessionChangeReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameProfessionChangeReq(message)),
            Err(err) => Err(err),
        },
        1509u32 => match super::game::ProfessionChangeResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameProfessionChangeResp(message)),
            Err(err) => Err(err),
        },
        1512u32 => match super::game::StoryCompleteReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameStoryCompleteReq(message)),
            Err(err) => Err(err),
        },
        1513u32 => match super::game::StoryCompleteResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameStoryCompleteResp(message)),
            Err(err) => Err(err),
        },
        1516u32 => match super::game::WeaponSelectReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameWeaponSelectReq(message)),
            Err(err) => Err(err),
        },
        1517u32 => match super::game::WeaponSelectResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameWeaponSelectResp(message)),
            Err(err) => Err(err),
        },
        1520u32 => match super::game::MainlineQueryReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameMainlineQueryReq(message)),
            Err(err) => Err(err),
        },
        1521u32 => match super::game::MainlineQueryResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameMainlineQueryResp(message)),
            Err(err) => Err(err),
        },
        1522u32 => match super::game::MainlineWriteReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GameMainlineWriteReq(message)),
            Err(err) => Err(err),
        },
        1523u32 => match super::game::MainlineWriteResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GameMainlineWriteResp(message)),
            Err(err) => Err(err),
        },
        20010u32 => match super::battle::BattleReadyReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleReadyReq(message)),
            Err(err) => Err(err),
        },
        20011u32 => match super::battle::BattleStartPush::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleStartPush(message)),
            Err(err) => Err(err),
        },
        20012u32 => match super::battle::BattleInputPush::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleInputPush(message)),
            Err(err) => Err(err),
        },
        20013u32 => match super::battle::BattleFramesPush::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleFramesPush(message)),
            Err(err) => Err(err),
        },
        20014u32 => match super::battle::BattleResyncReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleResyncReq(message)),
            Err(err) => Err(err),
        },
        20015u32 => match super::battle::BattleSnapshotPush::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleSnapshotPush(message)),
            Err(err) => Err(err),
        },
        20016u32 => match super::battle::BattleEndPush::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleEndPush(message)),
            Err(err) => Err(err),
        },
        20017u32 => match super::battle::BattleLeaveReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleLeaveReq(message)),
            Err(err) => Err(err),
        },
        20018u32 => match super::battle::BattleReviveReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleBattleReviveReq(message)),
            Err(err) => Err(err),
        },
        30000u32 => match super::town::TownMoveReport::decode(bytes) {
            Ok(message) => Ok(MessageType::TownTownMoveReport(message)),
            Err(err) => Err(err),
        },
        30001u32 => match super::town::ScenePlayerEnterPush::decode(bytes) {
            Ok(message) => Ok(MessageType::TownScenePlayerEnterPush(message)),
            Err(err) => Err(err),
        },
        30002u32 => match super::town::ScenePlayerLeavePush::decode(bytes) {
            Ok(message) => Ok(MessageType::TownScenePlayerLeavePush(message)),
            Err(err) => Err(err),
        },
        30003u32 => match super::town::ScenePlayerAppearancePush::decode(bytes) {
            Ok(message) => Ok(MessageType::TownScenePlayerAppearancePush(message)),
            Err(err) => Err(err),
        },
        30004u32 => match super::town::ScenePlayerStatesPush::decode(bytes) {
            Ok(message) => Ok(MessageType::TownScenePlayerStatesPush(message)),
            Err(err) => Err(err),
        },
        30005u32 => match super::town::TownPositionCorrectionPush::decode(bytes) {
            Ok(message) => Ok(MessageType::TownTownPositionCorrectionPush(message)),
            Err(err) => Err(err),
        },
        30006u32 => match super::town::TownPingReq::decode(bytes) {
            Ok(message) => Ok(MessageType::TownTownPingReq(message)),
            Err(err) => Err(err),
        },
        30007u32 => match super::town::TownPingResp::decode(bytes) {
            Ok(message) => Ok(MessageType::TownTownPingResp(message)),
            Err(err) => Err(err),
        },
        60000u32 => match super::battle_internal::BattleCreateReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleCreateReq(message)),
            Err(err) => Err(err),
        },
        60001u32 => match super::battle_internal::BattleCreateResp::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleCreateResp(message)),
            Err(err) => Err(err),
        },
        60002u32 => match super::battle_internal::BattleResultReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleResultReq(message)),
            Err(err) => Err(err),
        },
        60003u32 => match super::battle_internal::BattleRejoinReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleRejoinReq(message)),
            Err(err) => Err(err),
        },
        60004u32 => match super::battle_internal::BattleRejoinResp::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleRejoinResp(message)),
            Err(err) => Err(err),
        },
        60005u32 => match super::battle_internal::BattleCancelReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleCancelReq(message)),
            Err(err) => Err(err),
        },
        60006u32 => match super::battle_internal::BattleCancelResp::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleCancelResp(message)),
            Err(err) => Err(err),
        },
        60007u32 => match super::battle_internal::BattleRemovePartyMemberReq::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleRemovePartyMemberReq(message)),
            Err(err) => Err(err),
        },
        60008u32 => match super::battle_internal::BattleRemovePartyMemberResp::decode(bytes) {
            Ok(message) => Ok(MessageType::BattleInternalBattleRemovePartyMemberResp(message)),
            Err(err) => Err(err),
        },
        61000u32 => match super::town_internal::TownEnterSceneReq::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownEnterSceneReq(message)),
            Err(err) => Err(err),
        },
        61001u32 => match super::town_internal::TownEnterSceneResp::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownEnterSceneResp(message)),
            Err(err) => Err(err),
        },
        61002u32 => match super::town_internal::TownLeaveSceneReq::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownLeaveSceneReq(message)),
            Err(err) => Err(err),
        },
        61003u32 => match super::town_internal::TownLeaveSceneResp::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownLeaveSceneResp(message)),
            Err(err) => Err(err),
        },
        61004u32 => match super::town_internal::TownUpdateAppearanceReq::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownUpdateAppearanceReq(message)),
            Err(err) => Err(err),
        },
        61010u32 => match super::town_internal::TownSameScenePlayersReq::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownSameScenePlayersReq(message)),
            Err(err) => Err(err),
        },
        61011u32 => match super::town_internal::TownSameScenePlayersResp::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownSameScenePlayersResp(message)),
            Err(err) => Err(err),
        },
        61012u32 => match super::town_internal::TownScenePlayersReq::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownScenePlayersReq(message)),
            Err(err) => Err(err),
        },
        61013u32 => match super::town_internal::TownScenePlayersResp::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownScenePlayersResp(message)),
            Err(err) => Err(err),
        },
        61014u32 => match super::town_internal::TownNpcPresenceReq::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownNpcPresenceReq(message)),
            Err(err) => Err(err),
        },
        61015u32 => match super::town_internal::TownNpcPresenceResp::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownNpcPresenceResp(message)),
            Err(err) => Err(err),
        },
        61016u32 => match super::town_internal::TownEnterStandingSceneReq::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownEnterStandingSceneReq(message)),
            Err(err) => Err(err),
        },
        61017u32 => match super::town_internal::TownEnterStandingSceneResp::decode(bytes) {
            Ok(message) => Ok(MessageType::TownInternalTownEnterStandingSceneResp(message)),
            Err(err) => Err(err),
        },
        1u32 => match super::gateway_client::ServerStatusReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayClientServerStatusReq(message)),
            Err(err) => Err(err),
        },
        2u32 => match super::gateway_client::ServerStatusPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayClientServerStatusPush(message)),
            Err(err) => Err(err),
        },
        3u32 => match super::gateway_client::GatewayErrorResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayClientGatewayErrorResp(message)),
            Err(err) => Err(err),
        },
        4u32 => match super::gateway_client::GatewayPingReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayClientGatewayPingReq(message)),
            Err(err) => Err(err),
        },
        5u32 => match super::gateway_client::GatewayPingResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayClientGatewayPingResp(message)),
            Err(err) => Err(err),
        },
        100u32 => match super::gateway_internal::ServerRegReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalServerRegReq(message)),
            Err(err) => Err(err),
        },
        101u32 => match super::gateway_internal::ServerRegResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalServerRegResp(message)),
            Err(err) => Err(err),
        },
        102u32 => match super::gateway_internal::BindServiceReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalBindServiceReq(message)),
            Err(err) => Err(err),
        },
        103u32 => match super::gateway_internal::BindServiceResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalBindServiceResp(message)),
            Err(err) => Err(err),
        },
        104u32 => match super::gateway_internal::UnbindServiceReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalUnbindServiceReq(message)),
            Err(err) => Err(err),
        },
        105u32 => match super::gateway_internal::UnbindServiceResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalUnbindServiceResp(message)),
            Err(err) => Err(err),
        },
        106u32 => match super::gateway_internal::KickSessionReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalKickSessionReq(message)),
            Err(err) => Err(err),
        },
        107u32 => match super::gateway_internal::KickSessionRsp::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalKickSessionRsp(message)),
            Err(err) => Err(err),
        },
        108u32 => match super::gateway_internal::SessionOnlinePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalSessionOnlinePush(message)),
            Err(err) => Err(err),
        },
        109u32 => match super::gateway_internal::SessionOfflinePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalSessionOfflinePush(message)),
            Err(err) => Err(err),
        },
        110u32 => match super::gateway_internal::ServerOnlinePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalServerOnlinePush(message)),
            Err(err) => Err(err),
        },
        111u32 => match super::gateway_internal::ServerOfflinePush::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalServerOfflinePush(message)),
            Err(err) => Err(err),
        },
        112u32 => match super::gateway_internal::ForwardToServerReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalForwardToServerReq(message)),
            Err(err) => Err(err),
        },
        113u32 => match super::gateway_internal::ServiceLoadReportPush::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalServiceLoadReportPush(message)),
            Err(err) => Err(err),
        },
        114u32 => match super::gateway_internal::ServerPingReq::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalServerPingReq(message)),
            Err(err) => Err(err),
        },
        115u32 => match super::gateway_internal::ServerPongResp::decode(bytes) {
            Ok(message) => Ok(MessageType::GatewayInternalServerPongResp(message)),
            Err(err) => Err(err),
        },
        _ => Err(DecodeError::new("unknown message id")),
    }
}

pub fn encode_message(message: &MessageType) -> Option<(u32, Vec<u8>)> {
    match message {
        MessageType::GameCommonSuccessResp(msg) => Some((900u32, msg.encode_to_vec())),
        MessageType::GameCommonErrorResp(msg) => Some((901u32, msg.encode_to_vec())),
        MessageType::GameLoginReq(msg) => Some((1000u32, msg.encode_to_vec())),
        MessageType::GameLoginResp(msg) => Some((1001u32, msg.encode_to_vec())),
        MessageType::GameRegisterReq(msg) => Some((1002u32, msg.encode_to_vec())),
        MessageType::GameRegisterResp(msg) => Some((1003u32, msg.encode_to_vec())),
        MessageType::GamePlayerInfo(msg) => Some((1100u32, msg.encode_to_vec())),
        MessageType::GameCreateCharacterReq(msg) => Some((1200u32, msg.encode_to_vec())),
        MessageType::GameCreateCharacterResp(msg) => Some((1201u32, msg.encode_to_vec())),
        MessageType::GameFetchCharacterListReq(msg) => Some((1202u32, msg.encode_to_vec())),
        MessageType::GameFetchCharacterListResp(msg) => Some((1203u32, msg.encode_to_vec())),
        MessageType::GameSelectCharacterReq(msg) => Some((1204u32, msg.encode_to_vec())),
        MessageType::GameSelectCharacterResp(msg) => Some((1205u32, msg.encode_to_vec())),
        MessageType::GameReadSelectedCharacterReq(msg) => Some((1206u32, msg.encode_to_vec())),
        MessageType::GameReadSelectedCharacterResp(msg) => Some((1207u32, msg.encode_to_vec())),
        MessageType::GameFinishPrologueReq(msg) => Some((1208u32, msg.encode_to_vec())),
        MessageType::GameFinishPrologueResp(msg) => Some((1209u32, msg.encode_to_vec())),
        MessageType::GameDuelInviteReq(msg) => Some((1304u32, msg.encode_to_vec())),
        MessageType::GameDuelInviteResp(msg) => Some((1305u32, msg.encode_to_vec())),
        MessageType::GameDuelRespondReq(msg) => Some((1306u32, msg.encode_to_vec())),
        MessageType::GameDuelRespondResp(msg) => Some((1307u32, msg.encode_to_vec())),
        MessageType::GamePartyCreateReq(msg) => Some((1320u32, msg.encode_to_vec())),
        MessageType::GamePartyCreateResp(msg) => Some((1321u32, msg.encode_to_vec())),
        MessageType::GamePartyInviteReq(msg) => Some((1322u32, msg.encode_to_vec())),
        MessageType::GamePartyInviteResp(msg) => Some((1323u32, msg.encode_to_vec())),
        MessageType::GamePartyRespondReq(msg) => Some((1324u32, msg.encode_to_vec())),
        MessageType::GamePartyRespondResp(msg) => Some((1325u32, msg.encode_to_vec())),
        MessageType::GamePartyLeaveReq(msg) => Some((1326u32, msg.encode_to_vec())),
        MessageType::GamePartyLeaveResp(msg) => Some((1327u32, msg.encode_to_vec())),
        MessageType::GamePartyKickReq(msg) => Some((1328u32, msg.encode_to_vec())),
        MessageType::GamePartyKickResp(msg) => Some((1329u32, msg.encode_to_vec())),
        MessageType::GamePartyBrowseReq(msg) => Some((1330u32, msg.encode_to_vec())),
        MessageType::GamePartyBrowseResp(msg) => Some((1331u32, msg.encode_to_vec())),
        MessageType::GamePartyInspectReq(msg) => Some((1332u32, msg.encode_to_vec())),
        MessageType::GamePartyInspectResp(msg) => Some((1333u32, msg.encode_to_vec())),
        MessageType::GamePartyNearbyReq(msg) => Some((1334u32, msg.encode_to_vec())),
        MessageType::GamePartyNearbyResp(msg) => Some((1335u32, msg.encode_to_vec())),
        MessageType::GamePartyJoinReq(msg) => Some((1336u32, msg.encode_to_vec())),
        MessageType::GamePartyJoinResp(msg) => Some((1337u32, msg.encode_to_vec())),
        MessageType::GamePartyJoinRespondReq(msg) => Some((1338u32, msg.encode_to_vec())),
        MessageType::GamePartyJoinRespondResp(msg) => Some((1339u32, msg.encode_to_vec())),
        MessageType::GamePartyTransferCaptainReq(msg) => Some((1340u32, msg.encode_to_vec())),
        MessageType::GamePartyTransferCaptainResp(msg) => Some((1341u32, msg.encode_to_vec())),
        MessageType::GamePartyEnterDungeonReq(msg) => Some((1342u32, msg.encode_to_vec())),
        MessageType::GamePartyEnterDungeonResp(msg) => Some((1343u32, msg.encode_to_vec())),
        MessageType::GameEnterSceneReq(msg) => Some((1302u32, msg.encode_to_vec())),
        MessageType::GameEnterSceneResp(msg) => Some((1303u32, msg.encode_to_vec())),
        MessageType::GameLeaveSceneReq(msg) => Some((1308u32, msg.encode_to_vec())),
        MessageType::GameLeaveSceneResp(msg) => Some((1309u32, msg.encode_to_vec())),
        MessageType::GameAccountKickedPush(msg) => Some((1400u32, msg.encode_to_vec())),
        MessageType::GameBattleServerOfflinePush(msg) => Some((1401u32, msg.encode_to_vec())),
        MessageType::GameTownServerOfflinePush(msg) => Some((1402u32, msg.encode_to_vec())),
        MessageType::GameDuelInvitePush(msg) => Some((1410u32, msg.encode_to_vec())),
        MessageType::GameDuelStartPush(msg) => Some((1411u32, msg.encode_to_vec())),
        MessageType::GameDuelEndPush(msg) => Some((1412u32, msg.encode_to_vec())),
        MessageType::GamePartyInvitePush(msg) => Some((1420u32, msg.encode_to_vec())),
        MessageType::GamePartyStatePush(msg) => Some((1421u32, msg.encode_to_vec())),
        MessageType::GamePartyJoinRequestPush(msg) => Some((1422u32, msg.encode_to_vec())),
        MessageType::GamePartyDungeonStartPush(msg) => Some((1423u32, msg.encode_to_vec())),
        MessageType::GamePartyDungeonReturnPush(msg) => Some((1424u32, msg.encode_to_vec())),
        MessageType::GamePartyActionResultPush(msg) => Some((1425u32, msg.encode_to_vec())),
        MessageType::GameFashionWearReq(msg) => Some((1500u32, msg.encode_to_vec())),
        MessageType::GameFashionWearResp(msg) => Some((1501u32, msg.encode_to_vec())),
        MessageType::GameSkillSlotsSyncReq(msg) => Some((1504u32, msg.encode_to_vec())),
        MessageType::GameSkillSlotsSyncResp(msg) => Some((1505u32, msg.encode_to_vec())),
        MessageType::GamePetSyncReq(msg) => Some((1506u32, msg.encode_to_vec())),
        MessageType::GamePetSyncResp(msg) => Some((1507u32, msg.encode_to_vec())),
        MessageType::GameProfessionChangeReq(msg) => Some((1508u32, msg.encode_to_vec())),
        MessageType::GameProfessionChangeResp(msg) => Some((1509u32, msg.encode_to_vec())),
        MessageType::GameStoryCompleteReq(msg) => Some((1512u32, msg.encode_to_vec())),
        MessageType::GameStoryCompleteResp(msg) => Some((1513u32, msg.encode_to_vec())),
        MessageType::GameWeaponSelectReq(msg) => Some((1516u32, msg.encode_to_vec())),
        MessageType::GameWeaponSelectResp(msg) => Some((1517u32, msg.encode_to_vec())),
        MessageType::GameMainlineQueryReq(msg) => Some((1520u32, msg.encode_to_vec())),
        MessageType::GameMainlineQueryResp(msg) => Some((1521u32, msg.encode_to_vec())),
        MessageType::GameMainlineWriteReq(msg) => Some((1522u32, msg.encode_to_vec())),
        MessageType::GameMainlineWriteResp(msg) => Some((1523u32, msg.encode_to_vec())),
        MessageType::BattleBattleReadyReq(msg) => Some((20010u32, msg.encode_to_vec())),
        MessageType::BattleBattleStartPush(msg) => Some((20011u32, msg.encode_to_vec())),
        MessageType::BattleBattleInputPush(msg) => Some((20012u32, msg.encode_to_vec())),
        MessageType::BattleBattleFramesPush(msg) => Some((20013u32, msg.encode_to_vec())),
        MessageType::BattleBattleResyncReq(msg) => Some((20014u32, msg.encode_to_vec())),
        MessageType::BattleBattleSnapshotPush(msg) => Some((20015u32, msg.encode_to_vec())),
        MessageType::BattleBattleEndPush(msg) => Some((20016u32, msg.encode_to_vec())),
        MessageType::BattleBattleLeaveReq(msg) => Some((20017u32, msg.encode_to_vec())),
        MessageType::BattleBattleReviveReq(msg) => Some((20018u32, msg.encode_to_vec())),
        MessageType::TownTownMoveReport(msg) => Some((30000u32, msg.encode_to_vec())),
        MessageType::TownScenePlayerEnterPush(msg) => Some((30001u32, msg.encode_to_vec())),
        MessageType::TownScenePlayerLeavePush(msg) => Some((30002u32, msg.encode_to_vec())),
        MessageType::TownScenePlayerAppearancePush(msg) => Some((30003u32, msg.encode_to_vec())),
        MessageType::TownScenePlayerStatesPush(msg) => Some((30004u32, msg.encode_to_vec())),
        MessageType::TownTownPositionCorrectionPush(msg) => Some((30005u32, msg.encode_to_vec())),
        MessageType::TownTownPingReq(msg) => Some((30006u32, msg.encode_to_vec())),
        MessageType::TownTownPingResp(msg) => Some((30007u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleCreateReq(msg) => Some((60000u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleCreateResp(msg) => Some((60001u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleResultReq(msg) => Some((60002u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleRejoinReq(msg) => Some((60003u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleRejoinResp(msg) => Some((60004u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleCancelReq(msg) => Some((60005u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleCancelResp(msg) => Some((60006u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleRemovePartyMemberReq(msg) => Some((60007u32, msg.encode_to_vec())),
        MessageType::BattleInternalBattleRemovePartyMemberResp(msg) => Some((60008u32, msg.encode_to_vec())),
        MessageType::TownInternalTownEnterSceneReq(msg) => Some((61000u32, msg.encode_to_vec())),
        MessageType::TownInternalTownEnterSceneResp(msg) => Some((61001u32, msg.encode_to_vec())),
        MessageType::TownInternalTownLeaveSceneReq(msg) => Some((61002u32, msg.encode_to_vec())),
        MessageType::TownInternalTownLeaveSceneResp(msg) => Some((61003u32, msg.encode_to_vec())),
        MessageType::TownInternalTownUpdateAppearanceReq(msg) => Some((61004u32, msg.encode_to_vec())),
        MessageType::TownInternalTownSameScenePlayersReq(msg) => Some((61010u32, msg.encode_to_vec())),
        MessageType::TownInternalTownSameScenePlayersResp(msg) => Some((61011u32, msg.encode_to_vec())),
        MessageType::TownInternalTownScenePlayersReq(msg) => Some((61012u32, msg.encode_to_vec())),
        MessageType::TownInternalTownScenePlayersResp(msg) => Some((61013u32, msg.encode_to_vec())),
        MessageType::TownInternalTownNpcPresenceReq(msg) => Some((61014u32, msg.encode_to_vec())),
        MessageType::TownInternalTownNpcPresenceResp(msg) => Some((61015u32, msg.encode_to_vec())),
        MessageType::TownInternalTownEnterStandingSceneReq(msg) => Some((61016u32, msg.encode_to_vec())),
        MessageType::TownInternalTownEnterStandingSceneResp(msg) => Some((61017u32, msg.encode_to_vec())),
        MessageType::GatewayClientServerStatusReq(msg) => Some((1u32, msg.encode_to_vec())),
        MessageType::GatewayClientServerStatusPush(msg) => Some((2u32, msg.encode_to_vec())),
        MessageType::GatewayClientGatewayErrorResp(msg) => Some((3u32, msg.encode_to_vec())),
        MessageType::GatewayClientGatewayPingReq(msg) => Some((4u32, msg.encode_to_vec())),
        MessageType::GatewayClientGatewayPingResp(msg) => Some((5u32, msg.encode_to_vec())),
        MessageType::GatewayInternalServerRegReq(msg) => Some((100u32, msg.encode_to_vec())),
        MessageType::GatewayInternalServerRegResp(msg) => Some((101u32, msg.encode_to_vec())),
        MessageType::GatewayInternalBindServiceReq(msg) => Some((102u32, msg.encode_to_vec())),
        MessageType::GatewayInternalBindServiceResp(msg) => Some((103u32, msg.encode_to_vec())),
        MessageType::GatewayInternalUnbindServiceReq(msg) => Some((104u32, msg.encode_to_vec())),
        MessageType::GatewayInternalUnbindServiceResp(msg) => Some((105u32, msg.encode_to_vec())),
        MessageType::GatewayInternalKickSessionReq(msg) => Some((106u32, msg.encode_to_vec())),
        MessageType::GatewayInternalKickSessionRsp(msg) => Some((107u32, msg.encode_to_vec())),
        MessageType::GatewayInternalSessionOnlinePush(msg) => Some((108u32, msg.encode_to_vec())),
        MessageType::GatewayInternalSessionOfflinePush(msg) => Some((109u32, msg.encode_to_vec())),
        MessageType::GatewayInternalServerOnlinePush(msg) => Some((110u32, msg.encode_to_vec())),
        MessageType::GatewayInternalServerOfflinePush(msg) => Some((111u32, msg.encode_to_vec())),
        MessageType::GatewayInternalForwardToServerReq(msg) => Some((112u32, msg.encode_to_vec())),
        MessageType::GatewayInternalServiceLoadReportPush(msg) => Some((113u32, msg.encode_to_vec())),
        MessageType::GatewayInternalServerPingReq(msg) => Some((114u32, msg.encode_to_vec())),
        MessageType::GatewayInternalServerPongResp(msg) => Some((115u32, msg.encode_to_vec())),
        _ => None,
    }
}

pub fn get_message_size(message: &MessageType) -> usize {
    match message {
        MessageType::GameCommonSuccessResp(msg) => msg.encoded_len(),
        MessageType::GameCommonErrorResp(msg) => msg.encoded_len(),
        MessageType::GameLoginReq(msg) => msg.encoded_len(),
        MessageType::GameLoginResp(msg) => msg.encoded_len(),
        MessageType::GameRegisterReq(msg) => msg.encoded_len(),
        MessageType::GameRegisterResp(msg) => msg.encoded_len(),
        MessageType::GamePlayerInfo(msg) => msg.encoded_len(),
        MessageType::GameCreateCharacterReq(msg) => msg.encoded_len(),
        MessageType::GameCreateCharacterResp(msg) => msg.encoded_len(),
        MessageType::GameFetchCharacterListReq(msg) => msg.encoded_len(),
        MessageType::GameFetchCharacterListResp(msg) => msg.encoded_len(),
        MessageType::GameSelectCharacterReq(msg) => msg.encoded_len(),
        MessageType::GameSelectCharacterResp(msg) => msg.encoded_len(),
        MessageType::GameReadSelectedCharacterReq(msg) => msg.encoded_len(),
        MessageType::GameReadSelectedCharacterResp(msg) => msg.encoded_len(),
        MessageType::GameFinishPrologueReq(msg) => msg.encoded_len(),
        MessageType::GameFinishPrologueResp(msg) => msg.encoded_len(),
        MessageType::GameDuelInviteReq(msg) => msg.encoded_len(),
        MessageType::GameDuelInviteResp(msg) => msg.encoded_len(),
        MessageType::GameDuelRespondReq(msg) => msg.encoded_len(),
        MessageType::GameDuelRespondResp(msg) => msg.encoded_len(),
        MessageType::GamePartyCreateReq(msg) => msg.encoded_len(),
        MessageType::GamePartyCreateResp(msg) => msg.encoded_len(),
        MessageType::GamePartyInviteReq(msg) => msg.encoded_len(),
        MessageType::GamePartyInviteResp(msg) => msg.encoded_len(),
        MessageType::GamePartyRespondReq(msg) => msg.encoded_len(),
        MessageType::GamePartyRespondResp(msg) => msg.encoded_len(),
        MessageType::GamePartyLeaveReq(msg) => msg.encoded_len(),
        MessageType::GamePartyLeaveResp(msg) => msg.encoded_len(),
        MessageType::GamePartyKickReq(msg) => msg.encoded_len(),
        MessageType::GamePartyKickResp(msg) => msg.encoded_len(),
        MessageType::GamePartyBrowseReq(msg) => msg.encoded_len(),
        MessageType::GamePartyBrowseResp(msg) => msg.encoded_len(),
        MessageType::GamePartyInspectReq(msg) => msg.encoded_len(),
        MessageType::GamePartyInspectResp(msg) => msg.encoded_len(),
        MessageType::GamePartyNearbyReq(msg) => msg.encoded_len(),
        MessageType::GamePartyNearbyResp(msg) => msg.encoded_len(),
        MessageType::GamePartyJoinReq(msg) => msg.encoded_len(),
        MessageType::GamePartyJoinResp(msg) => msg.encoded_len(),
        MessageType::GamePartyJoinRespondReq(msg) => msg.encoded_len(),
        MessageType::GamePartyJoinRespondResp(msg) => msg.encoded_len(),
        MessageType::GamePartyTransferCaptainReq(msg) => msg.encoded_len(),
        MessageType::GamePartyTransferCaptainResp(msg) => msg.encoded_len(),
        MessageType::GamePartyEnterDungeonReq(msg) => msg.encoded_len(),
        MessageType::GamePartyEnterDungeonResp(msg) => msg.encoded_len(),
        MessageType::GameEnterSceneReq(msg) => msg.encoded_len(),
        MessageType::GameEnterSceneResp(msg) => msg.encoded_len(),
        MessageType::GameLeaveSceneReq(msg) => msg.encoded_len(),
        MessageType::GameLeaveSceneResp(msg) => msg.encoded_len(),
        MessageType::GameAccountKickedPush(msg) => msg.encoded_len(),
        MessageType::GameBattleServerOfflinePush(msg) => msg.encoded_len(),
        MessageType::GameTownServerOfflinePush(msg) => msg.encoded_len(),
        MessageType::GameDuelInvitePush(msg) => msg.encoded_len(),
        MessageType::GameDuelStartPush(msg) => msg.encoded_len(),
        MessageType::GameDuelEndPush(msg) => msg.encoded_len(),
        MessageType::GamePartyInvitePush(msg) => msg.encoded_len(),
        MessageType::GamePartyStatePush(msg) => msg.encoded_len(),
        MessageType::GamePartyJoinRequestPush(msg) => msg.encoded_len(),
        MessageType::GamePartyDungeonStartPush(msg) => msg.encoded_len(),
        MessageType::GamePartyDungeonReturnPush(msg) => msg.encoded_len(),
        MessageType::GamePartyActionResultPush(msg) => msg.encoded_len(),
        MessageType::GameFashionWearReq(msg) => msg.encoded_len(),
        MessageType::GameFashionWearResp(msg) => msg.encoded_len(),
        MessageType::GameSkillSlotsSyncReq(msg) => msg.encoded_len(),
        MessageType::GameSkillSlotsSyncResp(msg) => msg.encoded_len(),
        MessageType::GamePetSyncReq(msg) => msg.encoded_len(),
        MessageType::GamePetSyncResp(msg) => msg.encoded_len(),
        MessageType::GameProfessionChangeReq(msg) => msg.encoded_len(),
        MessageType::GameProfessionChangeResp(msg) => msg.encoded_len(),
        MessageType::GameStoryCompleteReq(msg) => msg.encoded_len(),
        MessageType::GameStoryCompleteResp(msg) => msg.encoded_len(),
        MessageType::GameWeaponSelectReq(msg) => msg.encoded_len(),
        MessageType::GameWeaponSelectResp(msg) => msg.encoded_len(),
        MessageType::GameMainlineQueryReq(msg) => msg.encoded_len(),
        MessageType::GameMainlineQueryResp(msg) => msg.encoded_len(),
        MessageType::GameMainlineWriteReq(msg) => msg.encoded_len(),
        MessageType::GameMainlineWriteResp(msg) => msg.encoded_len(),
        MessageType::BattleBattleReadyReq(msg) => msg.encoded_len(),
        MessageType::BattleBattleStartPush(msg) => msg.encoded_len(),
        MessageType::BattleBattleInputPush(msg) => msg.encoded_len(),
        MessageType::BattleBattleFramesPush(msg) => msg.encoded_len(),
        MessageType::BattleBattleResyncReq(msg) => msg.encoded_len(),
        MessageType::BattleBattleSnapshotPush(msg) => msg.encoded_len(),
        MessageType::BattleBattleEndPush(msg) => msg.encoded_len(),
        MessageType::BattleBattleLeaveReq(msg) => msg.encoded_len(),
        MessageType::BattleBattleReviveReq(msg) => msg.encoded_len(),
        MessageType::TownTownMoveReport(msg) => msg.encoded_len(),
        MessageType::TownScenePlayerEnterPush(msg) => msg.encoded_len(),
        MessageType::TownScenePlayerLeavePush(msg) => msg.encoded_len(),
        MessageType::TownScenePlayerAppearancePush(msg) => msg.encoded_len(),
        MessageType::TownScenePlayerStatesPush(msg) => msg.encoded_len(),
        MessageType::TownTownPositionCorrectionPush(msg) => msg.encoded_len(),
        MessageType::TownTownPingReq(msg) => msg.encoded_len(),
        MessageType::TownTownPingResp(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleCreateReq(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleCreateResp(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleResultReq(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleRejoinReq(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleRejoinResp(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleCancelReq(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleCancelResp(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleRemovePartyMemberReq(msg) => msg.encoded_len(),
        MessageType::BattleInternalBattleRemovePartyMemberResp(msg) => msg.encoded_len(),
        MessageType::TownInternalTownEnterSceneReq(msg) => msg.encoded_len(),
        MessageType::TownInternalTownEnterSceneResp(msg) => msg.encoded_len(),
        MessageType::TownInternalTownLeaveSceneReq(msg) => msg.encoded_len(),
        MessageType::TownInternalTownLeaveSceneResp(msg) => msg.encoded_len(),
        MessageType::TownInternalTownUpdateAppearanceReq(msg) => msg.encoded_len(),
        MessageType::TownInternalTownSameScenePlayersReq(msg) => msg.encoded_len(),
        MessageType::TownInternalTownSameScenePlayersResp(msg) => msg.encoded_len(),
        MessageType::TownInternalTownScenePlayersReq(msg) => msg.encoded_len(),
        MessageType::TownInternalTownScenePlayersResp(msg) => msg.encoded_len(),
        MessageType::TownInternalTownNpcPresenceReq(msg) => msg.encoded_len(),
        MessageType::TownInternalTownNpcPresenceResp(msg) => msg.encoded_len(),
        MessageType::TownInternalTownEnterStandingSceneReq(msg) => msg.encoded_len(),
        MessageType::TownInternalTownEnterStandingSceneResp(msg) => msg.encoded_len(),
        MessageType::GatewayClientServerStatusReq(msg) => msg.encoded_len(),
        MessageType::GatewayClientServerStatusPush(msg) => msg.encoded_len(),
        MessageType::GatewayClientGatewayErrorResp(msg) => msg.encoded_len(),
        MessageType::GatewayClientGatewayPingReq(msg) => msg.encoded_len(),
        MessageType::GatewayClientGatewayPingResp(msg) => msg.encoded_len(),
        MessageType::GatewayInternalServerRegReq(msg) => msg.encoded_len(),
        MessageType::GatewayInternalServerRegResp(msg) => msg.encoded_len(),
        MessageType::GatewayInternalBindServiceReq(msg) => msg.encoded_len(),
        MessageType::GatewayInternalBindServiceResp(msg) => msg.encoded_len(),
        MessageType::GatewayInternalUnbindServiceReq(msg) => msg.encoded_len(),
        MessageType::GatewayInternalUnbindServiceResp(msg) => msg.encoded_len(),
        MessageType::GatewayInternalKickSessionReq(msg) => msg.encoded_len(),
        MessageType::GatewayInternalKickSessionRsp(msg) => msg.encoded_len(),
        MessageType::GatewayInternalSessionOnlinePush(msg) => msg.encoded_len(),
        MessageType::GatewayInternalSessionOfflinePush(msg) => msg.encoded_len(),
        MessageType::GatewayInternalServerOnlinePush(msg) => msg.encoded_len(),
        MessageType::GatewayInternalServerOfflinePush(msg) => msg.encoded_len(),
        MessageType::GatewayInternalForwardToServerReq(msg) => msg.encoded_len(),
        MessageType::GatewayInternalServiceLoadReportPush(msg) => msg.encoded_len(),
        MessageType::GatewayInternalServerPingReq(msg) => msg.encoded_len(),
        MessageType::GatewayInternalServerPongResp(msg) => msg.encoded_len(),
        _ => 0,
    }
}

pub fn encode_raw_message(message: &MessageType, buf: &mut impl BufMut) {
    match message {
        MessageType::GameCommonSuccessResp(msg) => msg.encode_raw(buf),
        MessageType::GameCommonErrorResp(msg) => msg.encode_raw(buf),
        MessageType::GameLoginReq(msg) => msg.encode_raw(buf),
        MessageType::GameLoginResp(msg) => msg.encode_raw(buf),
        MessageType::GameRegisterReq(msg) => msg.encode_raw(buf),
        MessageType::GameRegisterResp(msg) => msg.encode_raw(buf),
        MessageType::GamePlayerInfo(msg) => msg.encode_raw(buf),
        MessageType::GameCreateCharacterReq(msg) => msg.encode_raw(buf),
        MessageType::GameCreateCharacterResp(msg) => msg.encode_raw(buf),
        MessageType::GameFetchCharacterListReq(msg) => msg.encode_raw(buf),
        MessageType::GameFetchCharacterListResp(msg) => msg.encode_raw(buf),
        MessageType::GameSelectCharacterReq(msg) => msg.encode_raw(buf),
        MessageType::GameSelectCharacterResp(msg) => msg.encode_raw(buf),
        MessageType::GameReadSelectedCharacterReq(msg) => msg.encode_raw(buf),
        MessageType::GameReadSelectedCharacterResp(msg) => msg.encode_raw(buf),
        MessageType::GameFinishPrologueReq(msg) => msg.encode_raw(buf),
        MessageType::GameFinishPrologueResp(msg) => msg.encode_raw(buf),
        MessageType::GameDuelInviteReq(msg) => msg.encode_raw(buf),
        MessageType::GameDuelInviteResp(msg) => msg.encode_raw(buf),
        MessageType::GameDuelRespondReq(msg) => msg.encode_raw(buf),
        MessageType::GameDuelRespondResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyCreateReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyCreateResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyInviteReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyInviteResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyRespondReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyRespondResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyLeaveReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyLeaveResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyKickReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyKickResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyBrowseReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyBrowseResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyInspectReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyInspectResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyNearbyReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyNearbyResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyJoinReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyJoinResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyJoinRespondReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyJoinRespondResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyTransferCaptainReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyTransferCaptainResp(msg) => msg.encode_raw(buf),
        MessageType::GamePartyEnterDungeonReq(msg) => msg.encode_raw(buf),
        MessageType::GamePartyEnterDungeonResp(msg) => msg.encode_raw(buf),
        MessageType::GameEnterSceneReq(msg) => msg.encode_raw(buf),
        MessageType::GameEnterSceneResp(msg) => msg.encode_raw(buf),
        MessageType::GameLeaveSceneReq(msg) => msg.encode_raw(buf),
        MessageType::GameLeaveSceneResp(msg) => msg.encode_raw(buf),
        MessageType::GameAccountKickedPush(msg) => msg.encode_raw(buf),
        MessageType::GameBattleServerOfflinePush(msg) => msg.encode_raw(buf),
        MessageType::GameTownServerOfflinePush(msg) => msg.encode_raw(buf),
        MessageType::GameDuelInvitePush(msg) => msg.encode_raw(buf),
        MessageType::GameDuelStartPush(msg) => msg.encode_raw(buf),
        MessageType::GameDuelEndPush(msg) => msg.encode_raw(buf),
        MessageType::GamePartyInvitePush(msg) => msg.encode_raw(buf),
        MessageType::GamePartyStatePush(msg) => msg.encode_raw(buf),
        MessageType::GamePartyJoinRequestPush(msg) => msg.encode_raw(buf),
        MessageType::GamePartyDungeonStartPush(msg) => msg.encode_raw(buf),
        MessageType::GamePartyDungeonReturnPush(msg) => msg.encode_raw(buf),
        MessageType::GamePartyActionResultPush(msg) => msg.encode_raw(buf),
        MessageType::GameFashionWearReq(msg) => msg.encode_raw(buf),
        MessageType::GameFashionWearResp(msg) => msg.encode_raw(buf),
        MessageType::GameSkillSlotsSyncReq(msg) => msg.encode_raw(buf),
        MessageType::GameSkillSlotsSyncResp(msg) => msg.encode_raw(buf),
        MessageType::GamePetSyncReq(msg) => msg.encode_raw(buf),
        MessageType::GamePetSyncResp(msg) => msg.encode_raw(buf),
        MessageType::GameProfessionChangeReq(msg) => msg.encode_raw(buf),
        MessageType::GameProfessionChangeResp(msg) => msg.encode_raw(buf),
        MessageType::GameStoryCompleteReq(msg) => msg.encode_raw(buf),
        MessageType::GameStoryCompleteResp(msg) => msg.encode_raw(buf),
        MessageType::GameWeaponSelectReq(msg) => msg.encode_raw(buf),
        MessageType::GameWeaponSelectResp(msg) => msg.encode_raw(buf),
        MessageType::GameMainlineQueryReq(msg) => msg.encode_raw(buf),
        MessageType::GameMainlineQueryResp(msg) => msg.encode_raw(buf),
        MessageType::GameMainlineWriteReq(msg) => msg.encode_raw(buf),
        MessageType::GameMainlineWriteResp(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleReadyReq(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleStartPush(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleInputPush(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleFramesPush(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleResyncReq(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleSnapshotPush(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleEndPush(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleLeaveReq(msg) => msg.encode_raw(buf),
        MessageType::BattleBattleReviveReq(msg) => msg.encode_raw(buf),
        MessageType::TownTownMoveReport(msg) => msg.encode_raw(buf),
        MessageType::TownScenePlayerEnterPush(msg) => msg.encode_raw(buf),
        MessageType::TownScenePlayerLeavePush(msg) => msg.encode_raw(buf),
        MessageType::TownScenePlayerAppearancePush(msg) => msg.encode_raw(buf),
        MessageType::TownScenePlayerStatesPush(msg) => msg.encode_raw(buf),
        MessageType::TownTownPositionCorrectionPush(msg) => msg.encode_raw(buf),
        MessageType::TownTownPingReq(msg) => msg.encode_raw(buf),
        MessageType::TownTownPingResp(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleCreateReq(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleCreateResp(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleResultReq(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleRejoinReq(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleRejoinResp(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleCancelReq(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleCancelResp(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleRemovePartyMemberReq(msg) => msg.encode_raw(buf),
        MessageType::BattleInternalBattleRemovePartyMemberResp(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownEnterSceneReq(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownEnterSceneResp(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownLeaveSceneReq(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownLeaveSceneResp(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownUpdateAppearanceReq(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownSameScenePlayersReq(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownSameScenePlayersResp(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownScenePlayersReq(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownScenePlayersResp(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownNpcPresenceReq(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownNpcPresenceResp(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownEnterStandingSceneReq(msg) => msg.encode_raw(buf),
        MessageType::TownInternalTownEnterStandingSceneResp(msg) => msg.encode_raw(buf),
        MessageType::GatewayClientServerStatusReq(msg) => msg.encode_raw(buf),
        MessageType::GatewayClientServerStatusPush(msg) => msg.encode_raw(buf),
        MessageType::GatewayClientGatewayErrorResp(msg) => msg.encode_raw(buf),
        MessageType::GatewayClientGatewayPingReq(msg) => msg.encode_raw(buf),
        MessageType::GatewayClientGatewayPingResp(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalServerRegReq(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalServerRegResp(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalBindServiceReq(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalBindServiceResp(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalUnbindServiceReq(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalUnbindServiceResp(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalKickSessionReq(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalKickSessionRsp(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalSessionOnlinePush(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalSessionOfflinePush(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalServerOnlinePush(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalServerOfflinePush(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalForwardToServerReq(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalServiceLoadReportPush(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalServerPingReq(msg) => msg.encode_raw(buf),
        MessageType::GatewayInternalServerPongResp(msg) => msg.encode_raw(buf),
        _ => {}
    }
}

#[cfg(feature = "serde-serialize")]
pub fn serialize_to_json(message: &MessageType) -> serde_json::Result<String> {
    match message {
        MessageType::GameCommonSuccessResp(msg) => serde_json::to_string(&msg),
        MessageType::GameCommonErrorResp(msg) => serde_json::to_string(&msg),
        MessageType::GameLoginReq(msg) => serde_json::to_string(&msg),
        MessageType::GameLoginResp(msg) => serde_json::to_string(&msg),
        MessageType::GameRegisterReq(msg) => serde_json::to_string(&msg),
        MessageType::GameRegisterResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePlayerInfo(msg) => serde_json::to_string(&msg),
        MessageType::GameCreateCharacterReq(msg) => serde_json::to_string(&msg),
        MessageType::GameCreateCharacterResp(msg) => serde_json::to_string(&msg),
        MessageType::GameFetchCharacterListReq(msg) => serde_json::to_string(&msg),
        MessageType::GameFetchCharacterListResp(msg) => serde_json::to_string(&msg),
        MessageType::GameSelectCharacterReq(msg) => serde_json::to_string(&msg),
        MessageType::GameSelectCharacterResp(msg) => serde_json::to_string(&msg),
        MessageType::GameReadSelectedCharacterReq(msg) => serde_json::to_string(&msg),
        MessageType::GameReadSelectedCharacterResp(msg) => serde_json::to_string(&msg),
        MessageType::GameFinishPrologueReq(msg) => serde_json::to_string(&msg),
        MessageType::GameFinishPrologueResp(msg) => serde_json::to_string(&msg),
        MessageType::GameDuelInviteReq(msg) => serde_json::to_string(&msg),
        MessageType::GameDuelInviteResp(msg) => serde_json::to_string(&msg),
        MessageType::GameDuelRespondReq(msg) => serde_json::to_string(&msg),
        MessageType::GameDuelRespondResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyCreateReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyCreateResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyInviteReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyInviteResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyRespondReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyRespondResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyLeaveReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyLeaveResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyKickReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyKickResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyBrowseReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyBrowseResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyInspectReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyInspectResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyNearbyReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyNearbyResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyJoinReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyJoinResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyJoinRespondReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyJoinRespondResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyTransferCaptainReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyTransferCaptainResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyEnterDungeonReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyEnterDungeonResp(msg) => serde_json::to_string(&msg),
        MessageType::GameEnterSceneReq(msg) => serde_json::to_string(&msg),
        MessageType::GameEnterSceneResp(msg) => serde_json::to_string(&msg),
        MessageType::GameLeaveSceneReq(msg) => serde_json::to_string(&msg),
        MessageType::GameLeaveSceneResp(msg) => serde_json::to_string(&msg),
        MessageType::GameAccountKickedPush(msg) => serde_json::to_string(&msg),
        MessageType::GameBattleServerOfflinePush(msg) => serde_json::to_string(&msg),
        MessageType::GameTownServerOfflinePush(msg) => serde_json::to_string(&msg),
        MessageType::GameDuelInvitePush(msg) => serde_json::to_string(&msg),
        MessageType::GameDuelStartPush(msg) => serde_json::to_string(&msg),
        MessageType::GameDuelEndPush(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyInvitePush(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyStatePush(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyJoinRequestPush(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyDungeonStartPush(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyDungeonReturnPush(msg) => serde_json::to_string(&msg),
        MessageType::GamePartyActionResultPush(msg) => serde_json::to_string(&msg),
        MessageType::GameFashionWearReq(msg) => serde_json::to_string(&msg),
        MessageType::GameFashionWearResp(msg) => serde_json::to_string(&msg),
        MessageType::GameSkillSlotsSyncReq(msg) => serde_json::to_string(&msg),
        MessageType::GameSkillSlotsSyncResp(msg) => serde_json::to_string(&msg),
        MessageType::GamePetSyncReq(msg) => serde_json::to_string(&msg),
        MessageType::GamePetSyncResp(msg) => serde_json::to_string(&msg),
        MessageType::GameProfessionChangeReq(msg) => serde_json::to_string(&msg),
        MessageType::GameProfessionChangeResp(msg) => serde_json::to_string(&msg),
        MessageType::GameStoryCompleteReq(msg) => serde_json::to_string(&msg),
        MessageType::GameStoryCompleteResp(msg) => serde_json::to_string(&msg),
        MessageType::GameWeaponSelectReq(msg) => serde_json::to_string(&msg),
        MessageType::GameWeaponSelectResp(msg) => serde_json::to_string(&msg),
        MessageType::GameMainlineQueryReq(msg) => serde_json::to_string(&msg),
        MessageType::GameMainlineQueryResp(msg) => serde_json::to_string(&msg),
        MessageType::GameMainlineWriteReq(msg) => serde_json::to_string(&msg),
        MessageType::GameMainlineWriteResp(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleReadyReq(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleStartPush(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleInputPush(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleFramesPush(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleResyncReq(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleSnapshotPush(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleEndPush(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleLeaveReq(msg) => serde_json::to_string(&msg),
        MessageType::BattleBattleReviveReq(msg) => serde_json::to_string(&msg),
        MessageType::TownTownMoveReport(msg) => serde_json::to_string(&msg),
        MessageType::TownScenePlayerEnterPush(msg) => serde_json::to_string(&msg),
        MessageType::TownScenePlayerLeavePush(msg) => serde_json::to_string(&msg),
        MessageType::TownScenePlayerAppearancePush(msg) => serde_json::to_string(&msg),
        MessageType::TownScenePlayerStatesPush(msg) => serde_json::to_string(&msg),
        MessageType::TownTownPositionCorrectionPush(msg) => serde_json::to_string(&msg),
        MessageType::TownTownPingReq(msg) => serde_json::to_string(&msg),
        MessageType::TownTownPingResp(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleCreateReq(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleCreateResp(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleResultReq(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleRejoinReq(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleRejoinResp(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleCancelReq(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleCancelResp(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleRemovePartyMemberReq(msg) => serde_json::to_string(&msg),
        MessageType::BattleInternalBattleRemovePartyMemberResp(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownEnterSceneReq(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownEnterSceneResp(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownLeaveSceneReq(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownLeaveSceneResp(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownUpdateAppearanceReq(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownSameScenePlayersReq(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownSameScenePlayersResp(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownScenePlayersReq(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownScenePlayersResp(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownNpcPresenceReq(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownNpcPresenceResp(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownEnterStandingSceneReq(msg) => serde_json::to_string(&msg),
        MessageType::TownInternalTownEnterStandingSceneResp(msg) => serde_json::to_string(&msg),
        MessageType::GatewayClientServerStatusReq(msg) => serde_json::to_string(&msg),
        MessageType::GatewayClientServerStatusPush(msg) => serde_json::to_string(&msg),
        MessageType::GatewayClientGatewayErrorResp(msg) => serde_json::to_string(&msg),
        MessageType::GatewayClientGatewayPingReq(msg) => serde_json::to_string(&msg),
        MessageType::GatewayClientGatewayPingResp(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalServerRegReq(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalServerRegResp(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalBindServiceReq(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalBindServiceResp(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalUnbindServiceReq(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalUnbindServiceResp(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalKickSessionReq(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalKickSessionRsp(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalSessionOnlinePush(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalSessionOfflinePush(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalServerOnlinePush(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalServerOfflinePush(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalForwardToServerReq(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalServiceLoadReportPush(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalServerPingReq(msg) => serde_json::to_string(&msg),
        MessageType::GatewayInternalServerPongResp(msg) => serde_json::to_string(&msg),
        _ => Ok("null".into()),
    }
}
