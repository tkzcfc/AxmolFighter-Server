#include "battle/BattleTypes.h"
#include "mugen/conf/MainCopyRules.h"
#include "mugen/conf/ReflectedConfig.h"

#include <spdlog/spdlog.h>

#include <utility>

namespace battle
{

bool validateBattleModeAndCopy(const BattleRoomConfig& config)
{
    switch (config.mode)
    {
    case BattleMode::Duel:
        if (config.copyId != 0 || config.partyDungeonId != 0)
        {
            spdlog::error("BattleRoom {}: duel cannot select a copy or party dungeon", config.battleId);
            return false;
        }
        return true;
    case BattleMode::PartyDungeon:
        if (config.players.size() < kMinPartyDungeonPlayers || config.players.size() > kMaxPartyDungeonPlayers)
        {
            spdlog::error("BattleRoom {}: party dungeon requires 2 to 4 players, received {}", config.battleId,
                          config.players.size());
            return false;
        }
        if (config.copyId <= 0 || config.partyDungeonId == 0)
        {
            spdlog::error("BattleRoom {}: party dungeon requires a copy and correlation id", config.battleId);
            return false;
        }
        // 引导前校验 Copy → Stage → 初始 Room，不能由 roomId 反查或替换副本。
        mugen::sim::WorldSetup setup;
        setup.roomId = config.roomId;
        setup.copyId = config.copyId;
        std::string error;
        if (!mugen::sim::validateWorldSetup(setup, error))
        {
            spdlog::error("BattleRoom {}: invalid copy setup: {}", config.battleId, error);
            return false;
        }
        const auto& chapters = mugen::conf::Config::instance().table<mugen::conf::ChapterConfig>();
        if (!mugen::conf::isVisibleMainCopy(chapters, config.copyId))
        {
            spdlog::error("BattleRoom {}: copy {} is not a visible main copy", config.battleId, config.copyId);
            return false;
        }
        return true;
    }
    spdlog::error("BattleRoom {}: rejected unknown battle mode {}", config.battleId,
                  static_cast<int32_t>(config.mode));
    return false;
}

std::optional<BattleRoomConfig> battleRoomConfigFromRequest(const PB::BattleInternal::BattleCreateReq& request,
                                                          float reconnectGraceSeconds)
{
    const auto modeCode = static_cast<std::int32_t>(request.mode());
    if ((modeCode != static_cast<std::int32_t>(BattleMode::Duel) &&
         modeCode != static_cast<std::int32_t>(BattleMode::PartyDungeon)) ||
        request.pvp() != (modeCode == static_cast<std::int32_t>(BattleMode::Duel)))
        return std::nullopt;

    BattleRoomConfig config;
    config.battleId = request.battle_id();
    config.roomId = request.room_id();
    config.randomSeed = request.random_seed();
    config.mode = static_cast<BattleMode>(modeCode);
    config.copyId = request.copy_id();
    config.partyDungeonId = request.party_dungeon_id();
    config.reconnectGraceSeconds = reconnectGraceSeconds;
    for (const auto& player : request.players())
    {
        PlayerSlot slot;
        slot.sessionId = player.session_id();
        slot.playerId = player.player_id();
        slot.characterId = player.character_id();
        slot.name = player.name();
        slot.classId = player.class_id();
        slot.slot = player.slot();
        slot.camp = player.camp();
        slot.level = player.level();
        slot.professionId = player.profession_id();
        if (player.has_profession_skill_authorization())
        {
            const auto& authorization = player.profession_skill_authorization();
            auto& ruleIds = slot.confirmedProfessionSkillRuleIds.emplace();
            ruleIds.reserve(authorization.confirmed_rule_ids_size());
            for (const auto id : authorization.confirmed_rule_ids())
                ruleIds.push_back(static_cast<mugen::conf::ProfessionSkillAccessRuleId>(id));
        }
        if (player.has_current_weapon_id())
            slot.currentWeaponId = player.current_weapon_id();
        slot.hotbar.assign(player.hotbar().begin(), player.hotbar().end());
        slot.appearance = player.appearance();
        slot.clickRunModeCode = player.click_run_mode();
        config.players.push_back(std::move(slot));
    }
    return config;
}

}  // namespace battle
