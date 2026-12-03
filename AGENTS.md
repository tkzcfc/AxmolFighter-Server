# AxmolFighter-Server

Clients connect only to the gateway.

| Service | Lang | service_id | Notes |
|---|---|---|---|
| gateway | Rust | — | Clients on `0.0.0.0:17000`, internal services on `127.0.0.1:17100` by default. Config: `game/gateway/gateway.toml`. Binding to 17100 is not a trust boundary: `ServerRegReq.auth_token` must match `gateway.auth_token` (constant-time compare); mismatch disconnects. Game/town/battle send the same secret from their configs. |
| game | Rust | 0 | PostgreSQL (`postgres:123456@127.0.0.1:5432/axmol_fighter`). Config: `game/game/game.toml` (`[tables] dir` points at `AxmolFighter-Config/table`; at startup `game/src/tables.rs` loads `hotbar_slot` / `profession` / `default_loadout` / `skill_tree` / skill-leaf upgrade rules via mlua) |
| battle | C++20 | 1 | `battle/`. Compiles the client's `AxmolFighter-Client/Source/mugen` (`mugen::sim`) with `RUNTIME_IN_AXMOL=0` |
| town | Rust | 2 | Config: `game/town/town.toml` (gateway + `[sync]` movement/AOI + required `[tables] dir`). At startup town loads `town.lua` for valid town map ids; relative table paths resolve from the config file's directory |

## Commands (PowerShell; start the gateway first)
- Start: `.\run-gateway.ps1`, then `.\run-game.ps1`, `.\run-town.ps1`, `.\run-battle.ps1 [config\battle_2.toml]`
- Start or stop gateway + game + town together: `start-stack.ps1` / `start-stack-bg.ps1` / `stop-stack.ps1`. **These don't include battle.**
- Rust: in `game/`, run `cargo build` / `cargo test`. The Cargo workspace is `game/Cargo.toml` (edition 2024, Rust 1.85 or newer).
- Battle: `run-battle.ps1` runs cmake configure/build Release and then the built binary (`battle/bin/Release/battle_server.exe` on Windows, `battle/bin/battle_server` on macOS/Linux). To build manually: `cmake -S battle -B battle/build && cmake --build battle/build --config Release`. Headless room-logic tests (no network): build and run `battle/bin/battle_tests` (or `battle/bin/Release/battle_tests.exe` on Windows).

## Rust workspace (`game/`)
`protocol` (protobuf sources in `pb/*.proto`), `base`, `backend-framework` (service ids in `src/service_id.rs`), `game`, `gateway`, `town`.

Accounts store salted Argon2 hashes in `accounts.password_hash VARCHAR(255) NOT NULL`. The initial accounts migration creates `password VARCHAR(128)`; `20261217000009_accounts_password_hash.sql` deletes existing plaintext rows (they cannot be converted) and renames the column. Development databases apply this on the next game-service start; they do not need a manual rebuild.

Skill progression is server-authoritative and free. Migration `20261219000011_character_skill_levels.sql` adds `character_skill_levels(character_id, leaf_id, level)` with a cascading character FK, composite primary key and `level >= 1`. Missing rows mean learned Lv1 only for leaves in the current profession's ancestor-chain skill trees; saved levels from other professions are retained. Each upgrade locks the owned character row (also used by profession changes), compares `expected_level`, then persists exactly +1. `upgradeLevelLimit` is the clickable cap; the next-level role requirement is `unlockRoleLevel + currentLevel * upgradeLevelStep`, preserving signed config values. Do not use `overflowLevelLimit`, charge `upgradeConsumeFactor`, or alter battle damage. Selection and progression share the session transition guard; cache confirmations must match the live account session, character and profession. Run the PostgreSQL integration test against an isolated schema with `AXMOL_TEST_DATABASE_URL=... cargo test -p game skill_upgrade_postgres -- --ignored`.

## Disconnect semantics
- Game reconnects to its gateway through `backend-framework/src/gateway_client.rs`. A gateway disconnect clears account/session routes, battle/town session indices, pending duels, selected characters and scene transition locks; it preserves `active_battles` and `player_battles` for late results and re-login/rejoin. Full shutdown still clears everything. Accepted results remove the `battle_id` record for deduplication, including when no player session is live.
- Battle and town exit on their own gateway disconnect; an external watchdog restarts them. Neither exits merely because a game instance goes offline.
- Town records the source game instance on each successful enter (including re-entry). When that instance goes offline, town removes only its players through normal scene removal, broadcasts leave to AOI neighbors and reclaims empty scenes.

## Protocol
- msg_id ranges:

  | Range | Owner |
  |---|---|
  | 1–19999 | game |
  | 20000–29999 | battle |
  | 30000–39999 | town |
  | 60000–60999 | internal game↔battle |
  | 61000–61999 | internal game↔town |

- Client frame, 11 bytes: `len:u32 cmd:u8 msg_id:u16 serial:i32`. Backend frames add `session_id:u32`, making 15 bytes.
- Serial: 0 means push, `-id` a request, `+id` a response.
- Internal game↔battle messages: `BattleCreateReq/Resp` 60000/60001, `BattleResultReq` 60002, `BattleRejoinReq/Resp` 60003/60004, `BattleCancelReq/Resp` 60005/60006.
- Free skill upgrade uses `SkillUpgradeReq/Resp` 1510/1511. Req: `leaf_id=1`, `profession_id=2`, `expected_level=3`. Resp: `code=1`, `message=2`, `leaf_id=3`, confirmed `level=4`, actual `profession_id=5`, `character_id:int64=6`. `CharacterInfo.skill_levels=17` carries `SkillLevelInfo{leaf_id=1, level=2}` on creation/list/selection; it includes current-chain Lv1 defaults plus all saved levels. Codes: 0 success, 2 missing/unowned character, 3 unknown leaf, 4 outside current chain, 5 cap, 6 role-level gate, 7 stale expected level, 8 profession mismatch, 401 invalid login/session, 405 battle, 409 transition, -1 internal error. Messages are English.
- Duel startup creates a room, binds both sessions, leaves town, then sends `DuelStartPush`. Any failure after creation sends `BattleCancelReq` to the same battle instance before local rollback. Cancel code 1 means already gone; other cancel failures are logged and rollback continues.
- After editing `.proto` files, run `AxmolFighter-Tools/protoc/run_proto_gen.ps1`. Keep `README.md` at the repo root in sync.

## Battle server rules (`battle/src`)
- It runs on a single yasio thread. **No coroutines or concurrencpp, and no while/sleep loops**; use yasio timers.
- `framework/` holds `BackendCodec`, `BackendClient` (gateway connection, registration, load report, delegate dispatch), `RpcManager`, `Logger` and `Protocol.h`. `protocol/` is generated code.
- No reconnect: when its own gateway disconnects, the battle server exits with code 1. An external watchdog restarts it. Do not add reconnect logic. A game instance going offline leaves rooms running.
- Known game instances come from the registration response's service snapshot and subsequent online/offline pushes. With no game online, results wait in a process-local FIFO capped at 1024; overflow logs and drops the oldest result. Game online flushes the queue; a failed send retains the head for the next online event or result send. The queue does not survive process restart.
- `BattleRoom::create` and `BattleRoomManager::createRoom` are the room-creation validation boundary (seating, camps, sessions, capacity, duplicate `battle_id`); `BattleCreateResp.code` values are listed in the root `README.md`.
- `BattleCreateReq`, `BattleRejoinReq` and `BattleCancelReq` are accepted only from game (`source.serviceId == kServiceIdGame`). Cancel additionally requires a `WaitingReady` room; it removes the room and its session routes without a `BattleResultReq`. Cancel codes: 0 cancelled, 1 room missing, 2 running/ended, 3 malformed request, 4 non-game source. Create uses `BattleCreateResp.code` 8 for a non-game source; rejoin uses code 4.
- Logs go through spdlog to `logs/battle_server.log`, in English.
- Battle server is the authority for loadouts: `BattleRoom` expands `BattlePlayerSpec.hotbar` into `PlayerSetup.hotbarLeafIds` and rejects the room if `mugen::loadout::validate` fails. The game service only checks slot ids and duplicates (`SkillSlotsSyncReq` error codes 3–6).
- Shared sim uses world snapshot version 19 and `.mgrp` replay v13. `WorldSetup` stores the starting/direct `roomId` and selected PvE `copyId`, not `mapKey` or `stageId`; room/PVP battle creation sets `copyId=0`. Pause/hitstop keeps one latest `PlayerControlComponent.pending` cast request, plus bounded release/direction state; all enter snapshot/hash, while active-frame request order remains intact. `PlayerInput.lateSteps` contains ordered `InputStep{direction, pressed, released}` values (maximum `kMaxLateCarryFrames`=12), archived by NetCodec/replay but not directly in world components. Late <12-frame input is replayed in source-frame order before the next frame body; only identical adjacent edge-free steps coalesce. Late ≥12-frame input keeps only newest direction/held. Missing input preserves state without edges/steps.
- `LockstepAuthority` accepts only strictly increasing source frames per slot. Reject duplicate/non-monotonic submissions, nonempty client-injected `lateSteps`, invalid directions/keys and edge transitions invalid against previously submitted held keys. Accepted state-only submissions return true; false means rejected. `needsInput` filters redundant/non-increasing frames before decoding; sources outside the 64-frame statistics window still advance the submitted frame/held and retain state. At consumption, validate carry from the applied authority held state; unreplayable edges become state-only and count in `droppedInputs`. Omit steps with unchanged direction and no edges; held repeat and attack phase advance only once per world frame. Do not repair edges. `late_input_test`, `battle_room_test` and `net_duel_sync_test` cover mixed-age redundant batches, carry ordering, repeated clicks, stale edges, rejection boundaries and held-key reconnect.
- On player disconnect, `releaseSlot` clears queued input, resets the submitted frame to the current advanced frame and injects Neutral/held=0/released=last held next frame; retain the seat for `reconnect_grace_seconds` (default 60). Rejoin waits for `BattleReadyReq`, then sends `BattleStartPush{resume=true}` and the current snapshot. Every snapshot send calls authority `rebaseSlot` to reset the receiving slot's submitted frame/held to the world snapshot and clear its future/carry input; this also applies to desync resync without reconnect. Client `NetBattleSync::resync(frame, snapshot, sampler)` drops pending local inputs and resets the sampler baseline from local snapshot direction/held, preserving physical key state. `RollbackSession` predicts unchanged state and includes ordered `lateSteps` in confirmation comparisons.
- Shared casting is pure `queryCastAvailability` → `prepareCast` → `commitCast`, with `CastSource{PlayerKey, AiDirect, Command}`. Only `AiDirect` checks SkillAi; preparation owns Buff/RNG/check-CD/use-count effects. AI queries/prepares candidates in priority/config order during selection; all failed attempts fall through to movement in the same frame. It writes one prepared request to `IntentComponent.aiCastCandidates[0]` (count 0 or 1); `SkillRequestSystem` only commits it, including consuming a blocked pending-hit request without retrying preparation. Skill books use `SkillEntryKey{kind, value}` (`BasicAction`, `Hotbar`, `Command`, `Monster`, `MonsterSpecial`); Buff skill targets are lowered to typed keys before runtime. Source-leaf `baseSkill` controls base-skill cooldown membership independently of loadout position; `castWhileHit` controls both cast availability and hit-FSM transitions (all current values false). Current client headless suite counts: Release 475 / Debug 476.
- It reads assets from `../AxmolFighter-Client/Content`, so the Client submodule must be present.
