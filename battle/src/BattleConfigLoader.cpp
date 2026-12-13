#include "BattleConfigLoader.h"

#include <charconv>
#include <cmath>
#include <cstdint>
#include <cstdlib>
#include <fstream>
#include <limits>
#include <spdlog/spdlog.h>
#include <system_error>

namespace
{
// Gateway routing reserves negative signed 32-bit values for non-instance targets.
constexpr std::uint32_t kMaxInstanceId = std::numeric_limits<std::int32_t>::max();
// Integer microseconds for the yasio tick; 0 divides, >1e6 truncates to 0us.
constexpr int kMinTickRate = 1;
constexpr int kMaxTickRate = 1000000;
constexpr int kMinGatewayPort = 1;
constexpr int kMaxGatewayPort = 65535;

std::string trim(const std::string& s)
{
    const auto start = s.find_first_not_of(" \t\r\n");
    if (start == std::string::npos)
        return "";
    const auto end = s.find_last_not_of(" \t\r\n");
    return s.substr(start, end - start + 1);
}

void stripInlineComment(std::string& line)
{
    char quote = '\0';
    for (std::size_t i = 0; i < line.size(); ++i)
    {
        const char c = line[i];
        if (quote != '\0')
        {
            // Only double-quoted strings have escapes. Keep their original bytes.
            if (quote == '"' && c == '\\')
                ++i;
            else if (c == quote)
                quote = '\0';
        }
        else if (c == '"' || c == '\'')
            quote = c;
        else if (c == '#')
        {
            line.erase(i);
            return;
        }
    }
}

std::string stripQuotes(const std::string& s)
{
    if (s.size() >= 2 && (s.front() == '"' || s.front() == '\'') && s.back() == s.front())
        return s.substr(1, s.size() - 2);
    return s;
}

void fail(std::string* error, const char* message)
{
    spdlog::error("{}", message);
    if (error)
        *error = message;
}

// A single leading '+' is an optional sign; a second sign is not a number.
bool consumeOptionalPlus(std::string& token)
{
    if (token.empty())
        return false;
    if (token.front() != '+')
        return true;
    token.erase(0, 1);
    return !token.empty() && token.front() != '+' && token.front() != '-';
}

template <typename T>
bool wholeNumber(const std::string& token, T& out)
{
    if (token.empty())
        return false;
    const char* const first = token.data();
    const char* const last = first + token.size();
    const auto result = std::from_chars(first, last, out);
    return result.ec == std::errc{} && result.ptr == last;
}

bool parseU32(std::string token, std::uint32_t& out)
{
    if (!consumeOptionalPlus(token) || token.front() == '-')
        return false;
    return wholeNumber(token, out);
}

bool parseInt(std::string token, int& out)
{
    if (!consumeOptionalPlus(token))
        return false;
    return wholeNumber(token, out);
}

bool parseFiniteFloat(std::string token, float& out)
{
    if (!consumeOptionalPlus(token))
        return false;
    const char* const first = token.data();
    const char* const last = first + token.size();
    const auto result = std::from_chars(first, last, out);
    if (result.ec != std::errc{} || result.ptr != last)
        return false;
    return std::isfinite(out);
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
        stripInlineComment(line);
        line = trim(line);
        if (line.empty())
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
            {
                std::uint32_t instanceId = 0;
                if (!parseU32(value, instanceId) || instanceId > kMaxInstanceId)
                {
                    fail(error, "server.instance_id must be an integer in 0..2147483647");
                    return false;
                }
                config.instanceId = instanceId;
            }
            else if (key == "tick_rate")
            {
                int tickRate = 0;
                if (!parseInt(value, tickRate) || tickRate < kMinTickRate || tickRate > kMaxTickRate)
                {
                    fail(error, "server.tick_rate must be an integer in 1..1000000");
                    return false;
                }
                config.tickRate = tickRate;
            }
            else if (key == "max_battles")
            {
                // 0 is an explicit stop-accepting policy, not a missing value.
                if (!parseU32(value, config.maxBattles))
                {
                    fail(error, "server.max_battles must be an unsigned 32-bit integer");
                    return false;
                }
            }
            else if (key == "max_sessions")
            {
                // 0 is an explicit stop-accepting policy, not a missing value.
                if (!parseU32(value, config.maxSessions))
                {
                    fail(error, "server.max_sessions must be an unsigned 32-bit integer");
                    return false;
                }
            }
            else if (key == "load_report_interval")
            {
                // Compared as m_loadReportTimer >= interval; non-positive fires every tick, non-finite never.
                float interval = 0.0f;
                if (!parseFiniteFloat(value, interval) || !(interval > 0.0f))
                {
                    fail(error, "server.load_report_interval must be a finite number greater than 0");
                    return false;
                }
                config.loadReportInterval = interval;
            }
            else if (key == "reconnect_grace_seconds")
            {
                float grace = 0.0f;
                if (!parseFiniteFloat(value, grace) || grace < 0.0f)
                {
                    fail(error,
                         "server.reconnect_grace_seconds must be a finite number greater than or equal to 0");
                    return false;
                }
                config.reconnectGraceSeconds = grace;
            }
            else if (key == "content_root")
                config.contentRoot = stripQuotes(value);
        }
        else if (section == "gateway")
        {
            if (key == "host")
                config.gatewayHost = stripQuotes(value);
            else if (key == "port")
            {
                int port = 0;
                if (!parseInt(value, port) || port < kMinGatewayPort || port > kMaxGatewayPort)
                {
                    fail(error, "gateway.port must be an integer in 1..65535");
                    return false;
                }
                config.gatewayPort = port;
            }
            else if (key == "auth_token")
                config.authToken = stripQuotes(value);
        }
    }

    return applyInternalAuthToken(config, authTokenEnv, error);
}
