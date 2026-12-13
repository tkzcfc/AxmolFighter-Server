#include "BattleConfigLoader.h"
#include "test_support.h"

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <filesystem>
#include <fstream>
#include <limits>
#include <string>

namespace
{
using battle_test::expect;

std::filesystem::path testTempDir()
{
    if (const char* tmpdir = std::getenv("TMPDIR"); tmpdir != nullptr && tmpdir[0] != '\0')
        return tmpdir;
    return std::filesystem::temp_directory_path();
}

std::filesystem::path writeToml(const std::string& body)
{
    static std::atomic<std::uint64_t> seq{0};
    const auto n = seq.fetch_add(1, std::memory_order_relaxed);
    const auto stamp = std::chrono::steady_clock::now().time_since_epoch().count();
    const auto dir = testTempDir();
    std::filesystem::create_directories(dir);
    const auto path =
        dir / ("axmol-battle-config-" + std::to_string(stamp) + "-" + std::to_string(n) + ".toml");
    std::ofstream out(path);
    out << body;
    return path;
}

constexpr const char* kToml = R"(
[server]
instance_id = 9
[gateway]
host = "10.0.0.2"
port = 17101
auth_token = "toml-token"
)";

constexpr const char* kAuth = "\n[gateway]\nauth_token = \"toml-token\"\n";

bool loadBody(const std::string& body, BattleServerConfig& config, std::string& error)
{
    const auto path = writeToml(body);
    const bool ok = loadBattleServerConfig(path.string(), config, nullptr, &error);
    std::filesystem::remove(path);
    return ok;
}

void expectReject(const std::string& body, const char* needle, const char* what)
{
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBody(body, config, error);
    expect(!ok && error.find(needle) != std::string::npos, what);
}

template <typename Check>
void expectAccept(const std::string& body, const char* what, Check check)
{
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBody(body, config, error);
    expect(ok && error.empty() && check(config), what);
}

void usesTomlWhenEnvUnset()
{
    const auto path = writeToml(kToml);
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig(path.string(), config, nullptr, &error);
    expect(ok && error.empty() && config.authToken == "toml-token" && config.instanceId == 9
               && config.gatewayHost == "10.0.0.2" && config.gatewayPort == 17101,
           "unset AXMOL_INTERNAL_AUTH_TOKEN keeps nonempty TOML auth_token");
    std::filesystem::remove(path);
}

void nonemptyEnvOverridesToml()
{
    const auto path = writeToml(kToml);
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig(path.string(), config, "env-token", &error);
    expect(ok && error.empty() && config.authToken == "env-token",
           "nonempty AXMOL_INTERNAL_AUTH_TOKEN overrides TOML auth_token");
    std::filesystem::remove(path);
}

void explicitEmptyEnvIsError()
{
    const auto path = writeToml(kToml);
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig(path.string(), config, "", &error);
    expect(!ok && config.authToken == "toml-token" && error.find("AXMOL_INTERNAL_AUTH_TOKEN") != std::string::npos,
           "explicitly empty AXMOL_INTERNAL_AUTH_TOKEN is a startup error");
    std::filesystem::remove(path);
}

void effectiveEmptyTokenIsError()
{
    const auto path = writeToml("[gateway]\nauth_token = \"\"\n");
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig(path.string(), config, nullptr, &error);
    expect(!ok && config.authToken.empty() && error.find("gateway.auth_token") != std::string::npos,
           "effective empty auth token is a startup error");
    std::filesystem::remove(path);
}

void handlesInlineComments()
{
    expectAccept(R"(
[server] # instance settings
instance_id = 17 # ignored = 99
content_root = "assets#part\\" # escaped backslash before the closing quote
[gateway] # connection settings
host = "host#name" # ignored
port = 17102#no space
auth_token = "token\"#part" # ignored
)",
                 "section and value comments preserve quoted hashes, escaped quotes and backslashes",
                 [](const BattleServerConfig& c) {
                     return c.instanceId == 17 && c.contentRoot == R"(assets#part\\)"
                            && c.gatewayHost == "host#name" && c.gatewayPort == 17102
                            && c.authToken == R"(token\"#part)";
                 });
    expectAccept(R"([gateway]
auth_token = 'literal#part\' # ignored
)",
                 "backslashes in single-quoted strings are literal",
                 [](const BattleServerConfig& c) { return c.authToken == R"(literal#part\)"; });
    expectReject("[gateway]\nauth_token = \"\" #comment\n", "gateway.auth_token",
                 "a trailing comment cannot supply an empty auth_token");
    expectReject("[gateway]\nauth_token = ''#comment\n", "gateway.auth_token",
                 "a commented empty literal auth_token is rejected");
}

void missingFileUsesEnvOverride()
{
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig("axmol-battle-auth-missing.toml", config, "env-only-token", &error);
    expect(ok && error.empty() && config.authToken == "env-only-token",
           "missing config still accepts nonempty AXMOL_INTERNAL_AUTH_TOKEN");
}

void missingFileWithoutEnvIsError()
{
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig("axmol-battle-auth-missing.toml", config, nullptr, &error);
    expect(!ok && config.authToken.empty() && error.find("gateway.auth_token") != std::string::npos,
           "missing config with unset env has an empty effective token");
}

void acceptsNumericBoundaries()
{
    expectAccept(std::string("[server]\ntick_rate = 1") + kAuth,
                 "tick_rate 1 is accepted",
                 [](const BattleServerConfig& c) { return c.tickRate == 1; });
    expectAccept(std::string("[server]\ntick_rate = 1000000") + kAuth,
                 "tick_rate 1000000 is accepted",
                 [](const BattleServerConfig& c) { return c.tickRate == 1000000; });
    expectAccept(std::string("[server]\ntick_rate = 00030") + kAuth,
                 "tick_rate leading zeros are decimal not octal",
                 [](const BattleServerConfig& c) { return c.tickRate == 30; });
    expectAccept(std::string("[gateway]\nport = 1\nauth_token = \"toml-token\"\n"),
                 "gateway.port 1 is accepted",
                 [](const BattleServerConfig& c) { return c.gatewayPort == 1; });
    expectAccept(std::string("[gateway]\nport = 65535\nauth_token = \"toml-token\"\n"),
                 "gateway.port 65535 is accepted",
                 [](const BattleServerConfig& c) { return c.gatewayPort == 65535; });
    expectAccept(std::string("[server]\nmax_battles = 0") + kAuth,
                 "max_battles 0 is accepted as stop-accepting",
                 [](const BattleServerConfig& c) { return c.maxBattles == 0; });
    expectAccept(std::string("[server]\nmax_sessions = 0") + kAuth,
                 "max_sessions 0 is accepted as stop-accepting",
                 [](const BattleServerConfig& c) { return c.maxSessions == 0; });
    expectAccept(std::string("[server]\ninstance_id = 0") + kAuth,
                 "instance_id 0 is accepted",
                 [](const BattleServerConfig& c) { return c.instanceId == 0; });
    expectAccept(std::string("[server]\ninstance_id = 2147483647") + kAuth,
                 "instance_id INT32_MAX is accepted",
                 [](const BattleServerConfig& c) {
                     return c.instanceId == std::numeric_limits<std::int32_t>::max();
                 });
    expectAccept(std::string("[server]\nmax_battles = 4294967295") + kAuth,
                 "max_battles UINT32_MAX is accepted without a business cap",
                 [](const BattleServerConfig& c) {
                     return c.maxBattles == std::numeric_limits<std::uint32_t>::max();
                 });
    expectAccept(std::string("[server]\nmax_sessions = 4294967295") + kAuth,
                 "max_sessions UINT32_MAX is accepted without a business cap",
                 [](const BattleServerConfig& c) {
                     return c.maxSessions == std::numeric_limits<std::uint32_t>::max();
                 });
    expectAccept(std::string("[server]\nreconnect_grace_seconds = 0") + kAuth,
                 "reconnect_grace_seconds 0 is accepted",
                 [](const BattleServerConfig& c) { return c.reconnectGraceSeconds == 0.0f; });
    expectAccept(std::string("[server]\nload_report_interval = 0.001") + kAuth,
                 "load_report_interval small positive is accepted",
                 [](const BattleServerConfig& c) { return c.loadReportInterval > 0.0f; });
    expectAccept(std::string("[server]\ntick_rate = 30 #normal") + kAuth,
                 "tick_rate inline comment is accepted",
                 [](const BattleServerConfig& c) { return c.tickRate == 30; });
    expectAccept(std::string("[server]\nload_report_interval = 5.0 #seconds") + kAuth,
                 "load_report_interval inline comment is accepted",
                 [](const BattleServerConfig& c) { return c.loadReportInterval == 5.0f; });
    expectAccept(std::string("[server]\ntick_rate = +30") + kAuth,
                 "tick_rate leading plus is accepted",
                 [](const BattleServerConfig& c) { return c.tickRate == 30; });
    expectAccept(std::string("[server]\ninstance_id = +9") + kAuth,
                 "instance_id leading plus is accepted",
                 [](const BattleServerConfig& c) { return c.instanceId == 9; });
    expectAccept(std::string("[server]\nload_report_interval = +5.0") + kAuth,
                 "load_report_interval leading plus is accepted",
                 [](const BattleServerConfig& c) { return c.loadReportInterval == 5.0f; });
    expectAccept(std::string("[server]\nreconnect_grace_seconds = +0") + kAuth,
                 "reconnect_grace_seconds leading plus is accepted",
                 [](const BattleServerConfig& c) { return c.reconnectGraceSeconds == 0.0f; });
}

void rejectsInvalidNumericValues()
{
    expectReject(std::string("[server]\ntick_rate = 0") + kAuth, "tick_rate",
                 "tick_rate 0 is rejected");
    expectReject(std::string("[server]\ntick_rate = 1000001") + kAuth, "tick_rate",
                 "tick_rate 1000001 is rejected");
    expectReject(std::string("[server]\ntick_rate = -1") + kAuth, "tick_rate",
                 "tick_rate negative is rejected");
    expectReject(std::string("[server]\ntick_rate = 30abc") + kAuth, "tick_rate",
                 "tick_rate trailing junk is rejected");
    expectReject(std::string("[server]\ntick_rate =") + kAuth, "tick_rate",
                 "tick_rate empty is rejected");
    expectReject(std::string("[server]\ntick_rate = 1.5") + kAuth, "tick_rate",
                 "tick_rate non-integer is rejected");
    expectReject(std::string("[gateway]\nport = 0\nauth_token = \"toml-token\"\n"), "port",
                 "gateway.port 0 is rejected");
    expectReject(std::string("[gateway]\nport = 65536\nauth_token = \"toml-token\"\n"), "port",
                 "gateway.port 65536 is rejected");
    expectReject(std::string("[gateway]\nport = -1\nauth_token = \"toml-token\"\n"), "port",
                 "gateway.port negative is rejected");
    expectReject(std::string("[gateway]\nport = 17100abc\nauth_token = \"toml-token\"\n"), "port",
                 "gateway.port trailing junk is rejected");
    expectReject(std::string("[server]\ninstance_id = -1") + kAuth, "instance_id",
                 "instance_id negative is rejected");
    expectReject(std::string("[server]\ninstance_id = 2147483648") + kAuth, "instance_id",
                 "instance_id INT32_MAX + 1 is rejected");
    expectReject(std::string("[server]\ninstance_id = 4294967295") + kAuth, "instance_id",
                 "instance_id UINT32_MAX is rejected");
    expectReject(std::string("[server]\ninstance_id = 4294967296") + kAuth, "instance_id",
                 "instance_id overflow is rejected");
    expectReject(std::string("[server]\ninstance_id = 1abc") + kAuth, "instance_id",
                 "instance_id trailing junk is rejected");
    expectReject(std::string("[server]\nmax_battles = -1") + kAuth, "max_battles",
                 "max_battles negative is rejected");
    expectReject(std::string("[server]\nmax_battles = 4294967296") + kAuth, "max_battles",
                 "max_battles overflow is rejected");
    expectReject(std::string("[server]\nmax_sessions = -1") + kAuth, "max_sessions",
                 "max_sessions negative is rejected");
    expectReject(std::string("[server]\nmax_sessions = 4294967296") + kAuth, "max_sessions",
                 "max_sessions overflow is rejected");
    expectReject(std::string("[server]\nmax_sessions =") + kAuth, "max_sessions",
                 "max_sessions empty is rejected");
    expectReject(std::string("[server]\nload_report_interval = 0") + kAuth, "load_report_interval",
                 "load_report_interval 0 is rejected");
    expectReject(std::string("[server]\nload_report_interval = -1") + kAuth, "load_report_interval",
                 "load_report_interval negative is rejected");
    expectReject(std::string("[server]\nload_report_interval = nan") + kAuth, "load_report_interval",
                 "load_report_interval NaN is rejected");
    expectReject(std::string("[server]\nload_report_interval = inf") + kAuth, "load_report_interval",
                 "load_report_interval Inf is rejected");
    expectReject(std::string("[server]\nload_report_interval = -inf") + kAuth, "load_report_interval",
                 "load_report_interval -Inf is rejected");
    expectReject(std::string("[server]\nload_report_interval = 5.0abc") + kAuth, "load_report_interval",
                 "load_report_interval trailing junk is rejected");
    expectReject(std::string("[server]\nload_report_interval =") + kAuth, "load_report_interval",
                 "load_report_interval empty is rejected");
    expectReject(std::string("[server]\nreconnect_grace_seconds = -1") + kAuth, "reconnect_grace_seconds",
                 "reconnect_grace_seconds negative is rejected");
    expectReject(std::string("[server]\nreconnect_grace_seconds = nan") + kAuth, "reconnect_grace_seconds",
                 "reconnect_grace_seconds NaN is rejected");
    expectReject(std::string("[server]\nreconnect_grace_seconds = inf") + kAuth, "reconnect_grace_seconds",
                 "reconnect_grace_seconds Inf is rejected");
    expectReject(std::string("[server]\nreconnect_grace_seconds = 60abc") + kAuth, "reconnect_grace_seconds",
                 "reconnect_grace_seconds trailing junk is rejected");
    expectReject(std::string("[server]\nreconnect_grace_seconds =") + kAuth, "reconnect_grace_seconds",
                 "reconnect_grace_seconds empty is rejected");
    expectReject(std::string("[server]\ntick_rate = ++30") + kAuth, "tick_rate",
                 "tick_rate double plus is rejected");
    expectReject(std::string("[server]\ntick_rate = +-30") + kAuth, "tick_rate",
                 "tick_rate plus-minus is rejected");
    expectReject(std::string("[server]\ntick_rate = +") + kAuth, "tick_rate",
                 "tick_rate plus empty is rejected");
    expectReject(std::string("[server]\nload_report_interval = ++5.0") + kAuth, "load_report_interval",
                 "load_report_interval double plus is rejected");
}

}

void runBattleConfigLoaderTests()
{
    usesTomlWhenEnvUnset();
    nonemptyEnvOverridesToml();
    explicitEmptyEnvIsError();
    effectiveEmptyTokenIsError();
    handlesInlineComments();
    missingFileUsesEnvOverride();
    missingFileWithoutEnvIsError();
    acceptsNumericBoundaries();
    rejectsInvalidNumericValues();
}
