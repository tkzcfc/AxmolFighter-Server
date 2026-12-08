#include "BattleConfigLoader.h"
#include "test_support.h"

#include <filesystem>
#include <fstream>
#include <string>

namespace
{
using battle_test::expect;

std::filesystem::path writeToml(const std::string& name, const std::string& body)
{
    const auto path = std::filesystem::temp_directory_path() / name;
    std::ofstream out(path);
    out << body;
    return path;
}

const char* kToml = R"(
[server]
instance_id = 9
[gateway]
host = "10.0.0.2"
port = 17101
auth_token = "toml-token"
)";

void usesTomlWhenEnvUnset()
{
    const auto path = writeToml("axmol-battle-auth-toml.toml", kToml);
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
    const auto path = writeToml("axmol-battle-auth-override.toml", kToml);
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig(path.string(), config, "env-token", &error);
    expect(ok && error.empty() && config.authToken == "env-token",
           "nonempty AXMOL_INTERNAL_AUTH_TOKEN overrides TOML auth_token");
    std::filesystem::remove(path);
}

void explicitEmptyEnvIsError()
{
    const auto path = writeToml("axmol-battle-auth-empty-env.toml", kToml);
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig(path.string(), config, "", &error);
    expect(!ok && config.authToken == "toml-token" && error.find("AXMOL_INTERNAL_AUTH_TOKEN") != std::string::npos,
           "explicitly empty AXMOL_INTERNAL_AUTH_TOKEN is a startup error");
    std::filesystem::remove(path);
}

void effectiveEmptyTokenIsError()
{
    const auto path = writeToml("axmol-battle-auth-empty-toml.toml",
                                "[gateway]\nauth_token = \"\"\n");
    BattleServerConfig config;
    std::string error;
    const bool ok = loadBattleServerConfig(path.string(), config, nullptr, &error);
    expect(!ok && config.authToken.empty() && error.find("gateway.auth_token") != std::string::npos,
           "effective empty auth token is a startup error");
    std::filesystem::remove(path);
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

}

void runBattleConfigLoaderTests()
{
    usesTomlWhenEnvUnset();
    nonemptyEnvOverridesToml();
    explicitEmptyEnvIsError();
    effectiveEmptyTokenIsError();
    missingFileUsesEnvOverride();
    missingFileWithoutEnvIsError();
}
