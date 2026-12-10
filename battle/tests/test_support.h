#pragma once
// 战斗服无网络测试共用的辅助：假发送端、断言与决斗房间配置。

#include "battle/BattleRoom.h"
#include "battle/BattleTypes.h"
#include "battle/IBattleSender.h"

#include "mugen/conf/CharacterClassRules.h"
#include "mugen/conf/ReflectedConfig.h"
#include "mugen/conf/tables/LoadoutTables.h"
#include "mugen/conf/tables/MapTables.h"
#include "mugen/sim/skill/LoadoutRules.h"

#include <cstdint>
#include <cstdio>
#include <string>
#include <vector>

namespace battle_test
{

struct FakeSender final : public battle::IBattleSender
{
    std::vector<PB::Battle::BattleStartPush> starts;
    std::vector<PB::Battle::BattleFramesPush> frames;
    std::vector<PB::Battle::BattleSnapshotPush> snapshots;
    std::vector<PB::Battle::BattleEndPush> ends;
    std::vector<PB::BattleInternal::BattleResultReq> results;
    // 与上面各列表一一对应的目标会话。
    std::vector<std::uint32_t> startTo;
    std::vector<std::uint32_t> framesTo;
    std::vector<std::uint32_t> snapshotTo;
    // 每条 BattleEndPush 发出时已发出的 BattleFramesPush 条数（检查发送顺序）。
    std::vector<std::size_t> endsAfterFrames;

    void sendStart(std::uint32_t session, const PB::Battle::BattleStartPush& p) override
    {
        starts.push_back(p);
        startTo.push_back(session);
    }
    void sendFrames(std::uint32_t session, const PB::Battle::BattleFramesPush& p) override
    {
        frames.push_back(p);
        framesTo.push_back(session);
    }
    void sendSnapshot(std::uint32_t session, const PB::Battle::BattleSnapshotPush& p) override
    {
        snapshots.push_back(p);
        snapshotTo.push_back(session);
    }
    void sendEnd(std::uint32_t, const PB::Battle::BattleEndPush& p) override
    {
        ends.push_back(p);
        endsAfterFrames.push_back(frames.size());
    }
    void sendResult(const PB::BattleInternal::BattleResultReq& r) override
    {
        results.push_back(r);
    }
};

// 累计失败条数。
inline int g_failures = 0;

inline void expect(bool cond, const char* what)
{
    if (cond)
    {
        std::printf("[PASS] %s\n", what);
    }
    else
    {
        std::printf("[FAIL] %s\n", what);
        ++g_failures;
    }
}

// 按 classId 的默认角色写入默认装配，形状与游戏服下发的 spec 一致：只列出非空栏位，slot 为 HotbarSlotId。
inline void setDefaultLoadout(battle::PlayerSlot& player)
{
    const auto roleId = mugen::character_class::defaultRoleId(*mugen::character_class::fromId(player.classId));
    const auto setup  = mugen::loadout::defaultSetup(*roleId);
    const auto& slots = mugen::conf::Config::instance().table<mugen::conf::HotbarSlotConfig>();
    player.professionId = static_cast<std::int32_t>(setup.professionId);
    player.hotbar.clear();
    for (std::size_t i = 0; i < setup.hotbarLeafIds.size(); ++i)
    {
        if (setup.hotbarLeafIds[i] == mugen::conf::SkillLeafId::None)
            continue;
        PB::Types::SkillSlotInfo entry;
        entry.set_slot(static_cast<std::int32_t>(slots[i].id));
        entry.set_leaf_id(static_cast<std::int32_t>(setup.hotbarLeafIds[i]));
        player.hotbar.push_back(entry);
    }
}

inline battle::BattleRoomConfig makeDuelConfig(std::uint32_t battleId)
{
    battle::BattleRoomConfig config;
    config.battleId   = battleId;
    config.roomId     = 30002;
    config.randomSeed = 42;
    config.mode       = battle::BattleMode::Duel;

    battle::PlayerSlot challenger;
    challenger.sessionId = 1001;
    challenger.playerId  = 11;
    challenger.name      = "Alice";
    challenger.classId   = 2;  // Ranger
    challenger.slot      = 0;
    challenger.camp      = 2;  // EntityCamp::Our
    challenger.level     = 1;
    config.players.push_back(challenger);

    battle::PlayerSlot target;
    target.sessionId = 1002;
    target.playerId  = 22;
    target.name      = "Bob";
    target.classId   = 4;  // Mage
    target.slot      = 1;
    target.camp      = 8;  // EntityCamp::Enemy
    target.level     = 2;
    config.players.push_back(target);

    for (auto& player : config.players)
        setDefaultLoadout(player);

    return config;
}

inline battle::BattleRoomConfig makePartyDungeonConfig(std::uint32_t battleId, std::size_t playerCount = 2)
{
    auto config = makeDuelConfig(battleId);
    config.mode = battle::BattleMode::PartyDungeon;
    config.copyId = 101;
    config.partyDungeonId = 9000000001ULL;
    config.roomId = mugen::conf::Config::instance().get<mugen::conf::StageConfig>(
        mugen::conf::Config::instance().get<mugen::conf::CopyConfig>(config.copyId).stageId).roomId;
    config.players.resize(playerCount);
    for (std::size_t i = 0; i < playerCount; ++i)
    {
        auto& player = config.players[i];
        player.sessionId = 1001u + static_cast<std::uint32_t>(i);
        player.playerId = 11 + static_cast<std::int64_t>(i) * 11;
        player.name = "Party" + std::to_string(i);
        player.classId = i % 3 == 0 ? 1 : (i % 3 == 1 ? 2 : 4);
        player.slot = static_cast<std::int32_t>(i);
        player.camp = static_cast<std::int32_t>(i == 0 ? mugen::EntityCamp::Our : mugen::EntityCamp::OurFriend);
        player.level = 1;
        battle_test::setDefaultLoadout(player);
    }
    return config;
}

}  // namespace battle_test
