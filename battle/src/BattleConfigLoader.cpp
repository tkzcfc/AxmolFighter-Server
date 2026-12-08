#include "BattleConfigLoader.h"

#include <cstdlib>
#include <fstream>
#include <spdlog/spdlog.h>

namespace
{
std::string trim(const std::string& s)
{
    const auto start = s.find_first_not_of(" \t\r\n");
    if (start == std::string::npos)
        return "";
    const auto end = s.find_last_not_of(" \t\r\n");
    return s.substr(start, end - start + 1);
}

std::string stripQuotes(const std::string& s)
{
    if (s.size() >= 2 && s.front() == '"' && s.back() == '"')
        return s.substr(1, s.size() - 2);
    return s;
}

void fail(std::string* error, const char* message)
{
    spdlog::error("{}", message);
    if (error)
        *error = message;
}

bool applyInternalAuthToken(BattleServerConfig& config, const char* authTokenEnv, std::string* error)
{
    if (authTokenEnv != nullptr)
    {
        if (authTokenEnv[0] == '\0')
        {
            fail(error, "AXMOL_INTERNAL_AUTH_TOKEN is set empty; a nonempty token is required");
            return false;
        }
        config.authToken = authTokenEnv;
    }

    if (config.authToken.empty())
    {
        fail(error, "gateway.auth_token must not be empty; set it in TOML or AXMOL_INTERNAL_AUTH_TOKEN");
        return false;
    }
    return true;
}

}

bool loadBattleServerConfig(const std::string& path, BattleServerConfig& config, std::string* error)
{
    return loadBattleServerConfig(path, config, std::getenv("AXMOL_INTERNAL_AUTH_TOKEN"), error);
}

bool loadBattleServerConfig(const std::string& path,
                            BattleServerConfig& config,
                            const char* authTokenEnv,
                            std::string* error)
{
    config = BattleServerConfig{};

    std::ifstream file(path);
    if (!file.is_open())
    {
        spdlog::warn("Config file not found: {}, using defaults", path);
        return applyInternalAuthToken(config, authTokenEnv, error);
    }

    std::string section;
    std::string line;
    while (std::getline(file, line))
    {
        line = trim(line);
        if (line.empty() || line[0] == '#')
            continue;

        if (line.front() == '[' && line.back() == ']')
        {
            section = line.substr(1, line.size() - 2);
            continue;
        }

        const auto eq = line.find('=');
        if (eq == std::string::npos)
            continue;

        const auto key = trim(line.substr(0, eq));
        const auto value = trim(line.substr(eq + 1));

        if (section == "server")
        {
            if (key == "instance_id")
                config.instanceId = static_cast<std::uint32_t>(std::stoul(value));
            else if (key == "tick_rate")
                config.tickRate = std::stoi(value);
            else if (key == "max_battles")
                config.maxBattles = static_cast<std::uint32_t>(std::stoul(value));
            else if (key == "max_sessions")
                config.maxSessions = static_cast<std::uint32_t>(std::stoul(value));
            else if (key == "load_report_interval")
                config.loadReportInterval = std::stof(value);
            else if (key == "reconnect_grace_seconds")
                config.reconnectGraceSeconds = std::stof(value);
            else if (key == "content_root")
                config.contentRoot = stripQuotes(value);
        }
        else if (section == "gateway")
        {
            if (key == "host")
                config.gatewayHost = stripQuotes(value);
            else if (key == "port")
                config.gatewayPort = std::stoi(value);
            else if (key == "auth_token")
                config.authToken = stripQuotes(value);
        }
    }

    return applyInternalAuthToken(config, authTokenEnv, error);
}
