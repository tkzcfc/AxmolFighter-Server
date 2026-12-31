// battle_tests 入口：按 --suite 运行无网络测试；无 suite 默认全跑。

#include "battle/BattleContent.h"
#include "test_support.h"

#include <cstdio>
#include <string>
#include <string_view>

void runBattleConfigLoaderTests();
void runBackendCodecTests();
void runBattleRoomTests();
void runPartyDungeonTests();
void runPartyNaturalTests();
void runPartyNaturalSelectedTests();
void runNetDuelTests();
void runBattleResultQueueTests();
void runLateInputTests();

namespace
{

struct Suite
{
    const char* name;
    void (*run)();
};

const Suite kSuites[] = {
    {"config", runBattleConfigLoaderTests},
    {"codec", runBackendCodecTests},
    {"room", runBattleRoomTests},
    {"party", runPartyDungeonTests},
    {"party-natural", runPartyNaturalTests},
    {"net-duel", runNetDuelTests},
    {"result-queue", runBattleResultQueueTests},
    {"late-input", runLateInputTests},
};

constexpr std::string_view kAll = "all";

void listSuites()
{
    std::printf("%s\n", kAll.data());
    for (const auto& suite : kSuites)
        std::printf("%s\n", suite.name);
}

bool knownSuite(std::string_view name)
{
    if (name == kAll)
        return true;
    for (const auto& suite : kSuites)
    {
        if (name == suite.name)
            return true;
    }
    return false;
}

void runSuite(std::string_view name)
{
    if (name == kAll)
    {
        for (const auto& suite : kSuites)
            suite.run();
        return;
    }
    for (const auto& suite : kSuites)
    {
        if (name == suite.name)
        {
            suite.run();
            return;
        }
    }
}

}

int main(int argc, char* argv[])
{
    std::string contentRoot = MUGEN_CONTENT_DIR;
    std::string suite = "all";
    bool listOnly = false;

    for (int i = 1; i < argc; ++i)
    {
        const std::string arg = argv[i];
        if (arg == "--list")
        {
            listOnly = true;
            continue;
        }
        if (arg == "--suite")
        {
            if (i + 1 >= argc)
            {
                std::fprintf(stderr, "--suite requires a name\n");
                return 1;
            }
            suite = argv[++i];
            continue;
        }
        if (arg.rfind("--", 0) == 0)
        {
            std::fprintf(stderr, "unknown flag %s\n", arg.c_str());
            return 1;
        }
        contentRoot = arg;
    }

    if (listOnly)
    {
        listSuites();
        return 0;
    }

    if (!knownSuite(suite))
    {
        std::fprintf(stderr, "unknown suite %s\n", suite.c_str());
        return 1;
    }

    // 配置文件和线路协议测试不依赖战斗资源。
    if (suite != "config" && suite != "codec" && !battle::mountBattleContent(contentRoot))
    {
        std::fprintf(stderr, "failed to mount content at %s\n", contentRoot.c_str());
        return 1;
    }

    // 只有显式选择自然战斗时才允许读取隔离交接目录；全量回归不产生交接文件。
    if (suite == "party-natural")
        runPartyNaturalSelectedTests();
    else
        runSuite(suite);

    if (battle_test::g_failures != 0)
    {
        std::fprintf(stderr, "%d test(s) failed\n", battle_test::g_failures);
        return 1;
    }
    if (suite == kAll)
        std::printf("all battle tests passed\n");
    else
        std::printf("%s tests passed\n", suite.c_str());
    return 0;
}
