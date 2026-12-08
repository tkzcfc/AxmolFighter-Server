#pragma once

#include "BattleServer.h"

#include <string>

// Loads battle TOML. Nonempty AXMOL_INTERNAL_AUTH_TOKEN overrides gateway.auth_token.
// Explicitly empty env or an effective empty token is a startup error; there is no code default.
bool loadBattleServerConfig(const std::string& path, BattleServerConfig& config, std::string* error = nullptr);

// authTokenEnv is nullptr when AXMOL_INTERNAL_AUTH_TOKEN is unset, empty when it is set empty.
bool loadBattleServerConfig(const std::string& path,
                            BattleServerConfig& config,
                            const char* authTokenEnv,
                            std::string* error);
