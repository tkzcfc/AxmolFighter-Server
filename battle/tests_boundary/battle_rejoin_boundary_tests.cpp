// Public onServerRequest BattleRejoin boundary: malformed Game source -> code 5,
// non-Game source -> code 4. No init/run/network/content mount, no manager state.

#include "BattleServer.h"
#include "framework/BackendCodec.h"
#include "game_battle.pb.h"

#include <cstdint>
#include <cstdio>
#include <string>
#include <string_view>

namespace
{

int g_failures = 0;

void expect(bool cond, const char* what)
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

bool isTerminalRejoinCode(std::int32_t code)
{
    return code == 1 || code == 2 || code == 3;
}

bool isInvalidRejoinReq(std::string_view payload)
{
    PB::BattleInternal::BattleRejoinReq req;
    return !battle::parsePayload(req, payload);
}

battle::BackendFrame makeRejoinFrame(std::string_view payload)
{
    battle::BackendFrame frame;
    frame.cmd = battle::kBackendCmdBusiness;
    frame.msgId = static_cast<std::uint16_t>(PB::BattleInternal::BattleRejoinReq::Id);
    frame.serial = -1;
    frame.payload = payload;
    return frame;
}

void expectRejoinResp(BattleServer& server,
                      battle::BackendClient& client,
                      battle::ServerSource source,
                      std::string_view payload,
                      std::int32_t expectedCode,
                      const char* expectedMessage,
                      const char* what)
{
    const auto frame = makeRejoinFrame(payload);
    const auto msg = server.onServerRequest(client, source, frame);
    if (!msg)
    {
        expect(false, what);
        return;
    }

    expect(msg->msgId == static_cast<std::uint16_t>(PB::BattleInternal::BattleRejoinResp::Id),
           what);

    PB::BattleInternal::BattleRejoinResp resp;
    if (!battle::parsePayload(resp, msg->payload))
    {
        expect(false, what);
        return;
    }

    expect(resp.code() == expectedCode, what);
    expect(resp.message() == expectedMessage, what);
    expect(!isTerminalRejoinCode(resp.code()), what);
    expect(resp.code() != 0, what);
}

}  // namespace

int main()
{
    BattleServer server;
    battle::BackendClient client;

    const std::string truncatedVarint{"\x08\x80", 2};
    const std::string truncatedLenDelim{"\x0a\x04\x00", 3};
    const std::string invalidWireType{"\x0f", 1};

    {
        PB::BattleInternal::BattleRejoinReq emptyReq;
        expect(battle::parsePayload(emptyReq, std::string_view{}),
               "empty payload parses as default BattleRejoinReq and is not used as a malformation");
    }

    expect(isInvalidRejoinReq(truncatedVarint), "truncated varint fails BattleRejoinReq parse");
    expect(isInvalidRejoinReq(truncatedLenDelim), "truncated length-delimited field fails BattleRejoinReq parse");
    expect(isInvalidRejoinReq(invalidWireType), "invalid wire type fails BattleRejoinReq parse");

    const battle::ServerSource game{battle::kServiceIdGame, 1};
    const battle::ServerSource town{battle::kServiceIdTown, 1};
    const battle::ServerSource battleService{battle::kServiceIdBattle, 2};
    const battle::ServerSource unknown{99, 1};

    if (isInvalidRejoinReq(truncatedVarint))
    {
        expectRejoinResp(server, client, game, truncatedVarint, 5, "invalid BattleRejoinReq",
                         "Game truncated varint returns BattleRejoinResp code 5");
        expectRejoinResp(server, client, town, truncatedVarint, 4, "source is not game",
                         "Town truncated varint returns BattleRejoinResp code 4");
    }

    if (isInvalidRejoinReq(truncatedLenDelim))
    {
        expectRejoinResp(server, client, game, truncatedLenDelim, 5, "invalid BattleRejoinReq",
                         "Game truncated length-delimited returns BattleRejoinResp code 5");
        expectRejoinResp(server, client, battleService, truncatedLenDelim, 4, "source is not game",
                         "Battle-service truncated length-delimited returns BattleRejoinResp code 4");
    }

    if (isInvalidRejoinReq(invalidWireType))
    {
        expectRejoinResp(server, client, game, invalidWireType, 5, "invalid BattleRejoinReq",
                         "Game invalid wire type returns BattleRejoinResp code 5");
        expectRejoinResp(server, client, unknown, invalidWireType, 4, "source is not game",
                         "Unknown service invalid wire type returns BattleRejoinResp code 4");
    }

    {
        battle::BackendFrame frame = makeRejoinFrame(truncatedVarint);
        frame.msgId = 59999;
        const auto msg = server.onServerRequest(client, game, frame);
        expect(msg == nullptr, "unhandled msg_id returns nullptr from onServerRequest");
    }

    if (g_failures != 0)
    {
        std::fprintf(stderr, "%d test(s) failed\n", g_failures);
        return 1;
    }
    std::printf("battle_rejoin_boundary_tests passed\n");
    return 0;
}
