# AxmolFighter-Server

本地联调用的服务端集合。拓扑固定为 **1 个 gateway + 1 个 game + 1 个 town + N 个 battle**：客户端只连 gateway；game / battle / town 作为后端主动连 gateway 注册，再由 gateway 按 `msg_id` 分流。当前架构同一时刻只运行一个 game 和一个 town；battle 通过增加进程横向扩容，每个 battle 进程内部仍是单线程（yasio 事件循环）。

## 服务一览

| 服务 | 技术 | service_id | 默认端口 / 连接 | 职责 |
|------|------|-------------|-----------------|------|
| gateway | Rust | — | 客户端 `0.0.0.0:17000`；内部 `127.0.0.1:17100` | 接入、路由、会话绑定；单点 |
| game | Rust | `0` | 连 gateway `127.0.0.1:17100`；Postgres | 账号、角色、业务逻辑；单点 |
| battle | C++ | `1` | 连 gateway `127.0.0.1:17100` | 战斗房间、tick、同步；可多进程 |
| town | Rust | `2` | 连 gateway `127.0.0.1:17100` | 城镇场景；单点 |

`service_id` 定义见 [`game/backend-framework/src/service_id.rs`](game/backend-framework/src/service_id.rs)，路由与监听地址见 [`game/gateway/gateway.toml`](game/gateway/gateway.toml)。

## 拓扑与路由

```mermaid
flowchart LR
  Client[Client] -->|"17000"| Gateway[gateway]
  Gateway -->|"17100 注册 / 路由"| Game[game]
  Gateway -->|"17100 注册 / 路由"| Battle[battle × N]
  Gateway -->|"17100 注册 / 路由"| Town[town]
  Game -->|"服务间 RPC via gateway"| Battle
  Game -->|"服务间 RPC via gateway"| Town
  Game --> DB[(Postgres)]
  Battle --> Content[Client Content]
```

要点：

- **客户端**只连 gateway 的 `client_listen`（默认 `:17000`），不直接连任何后端服务。
- **后端**（game / battle / town）主动连 gateway 的 `internal_listen`（默认 `127.0.0.1:17100`）并注册。gateway 是唯一接入点，也是单点故障源（SPOF）：gateway 不可用时客户端全部断线。
- 客户端的业务消息按 **msg_id** 路由：
  - `1–19999` → game（`require_binding = false`）
  - `20000–29999` → battle（`require_binding = true`）
  - `30000–39999` → town（`require_binding = true`）
- **game 是单点的业务入口**：所有客户端业务消息固定发给当前的 game，不存在多活 game 切换。battle / town 不接收未绑定会话，玩家必须先经 game 把会话绑定到具体的 battle / town 实例（例如建战斗、进城镇）。
- game 通过 gateway 向 battle / town 发**服务间 RPC**。内部协议范围：`60000–60999` game↔battle，`61000–61999` game↔town。
- battle 读取客户端 Content 下打包好的 `Content/mugen/config/config.bin`（含 `schemaHash` 校验），并加载战斗资源；game / town 读取 Lua 源表。

## 故障、重连与数据

- **gateway**：监听 bind 或 accept 失败时进程以非零码退出，不会只记一条日志后继续运行；收到正常信号关闭视为成功退出。gateway 断线会影响所有客户端，后端按各自策略处理。
- **game**：与 gateway 的连接断开后自动重连。重连/重注册只保留 `active_battles` 和 `player_battles`，用于接收迟到的战斗结果以及玩家重新登录后的再入；账号 / 战斗 / 城镇会话绑定、待定决斗、选角缓存与场景切换锁都会清除。**game 进程重启会丢进行中的战斗再入 / 结果索引**；账号和角色数据在 Postgres 中持久化，不受影响。正式关闭时清空全部运行时记录。
- **town**：采用**干净重连**。与 gateway 断开时清空全部临时状态（场景、玩家、AOI、会话、进入记录），然后按配置间隔重试并用同一实例 id 重新注册；它不恢复玩家，也不恢复旧 session id。玩家重新通过 game 进入城镇。主动停止时正常退出，不进入重连。
- **battle**：**不重连**。自身与 gateway 断开或连接失败时以非零码退出，由外部守护进程重启。`watch-battle.ps1` 只构建一次，之后仅在进程非零退出时重启；`run-battle.ps1` 是单次构建并运行。某个 game 实例下线不会停止 battle 房间。战斗结果缓存是**进程内 FIFO**，上限 1024 条，溢出时丢弃最旧结果，无 ACK、无持久化；battle 进程重启会丢失进行中的战斗和未送达结果。

同一连接重复登录仍验证账号密码。当前账号的有效会话重复登录同一账号时，保留所选角色、城镇、队伍和战斗状态；登录其他账号返回 401，切换账号需建立新连接。已被另一连接替换的旧会话不能通过重复登录重新取得账号归属。新连接首次登录仍按既有规则替换该账号的旧连接。

副本断线后保留的队员用新连接登录、选择原角色，再按普通流程进入城镇，不重入旧副本，也不夺回已移交的队长。该连接没有旧副本的战斗归属时，可普通退队；仍在旧副本中的队友继续，冻结结算名单保持不变。当前副本成员主动离开则必须匹配原战斗、实例和 session 归属，走单人移除与返城流程。

Town 的失败进入请求仍消耗进入序号，但不转移已有玩家或进入记录的 game 实例归属；成功进入后才更新归属。离场请求和外观更新也核对来源 game 实例。移动校验先扩大整数范围再计算坐标差和距离，极端 `i32` 坐标仍受同一移动预算约束。

Rust 后端同一 session 的新会话等待前代 `on_stop` 完成后才创建、启动；等待不阻塞网关读循环中的 RPC 响应处理。正式关闭先拒绝新会话和服务间业务入队，再取消并回收会话与分发任务；两者共享 15 秒期限，超时后中止并等待任务结束。随后关闭网关任务（另有 15 秒期限），最后仅调用一次 `on_shutdown`。同步阻塞回调无法由 Tokio 中止。

game / town 的 `gateway.reconnect_interval` 必须大于零，缺省仍为 3 秒。同一账号的业务请求按账号串行处理。取得许可后，再核对原连接凭据、账号和所选角色。新连接接管前须等待已接受的存储操作与缓存确认完成。断线撤销连接凭据，但不取消已接受的存储操作。不同账号互不等待。该顺序约束不替代数据库事务，也不覆盖跨 game 进程的数据协调。

副本个人离场进入 `Removing` 后，以及启动失败进入回滚时，剩余工作不再写账号数据，先释放账号许可再等待远端确认。原场次的切换保护仍然生效。收到迟到回复时再次核对原登录会话和场次，避免让新连接退队或清除新战斗路由。

决斗邀请与接战共用进行中战斗的拒绝条件，包含 Create 成功后等待 Gateway 绑定、尚未建立 session 战斗路由的窗口。

Duel 再入仅把目标 battle 实例的权威回复 `NoBattle / Ended / NoPlayer` 视为当前玩家不可再入的确认，并核对请求捕获的账号、连接、战斗、实例及运行时代次。确认后只清理该玩家对应的战斗归属，保留队友与战斗结算记录，允许普通返城。通信失败、解析失败、非终局错误或失效的迟到回复不能据此清除可恢复的战斗；选角返回可重试的战斗错误。

时装、武器和宠物整表同步遇到非法字段时整单拒绝，不跳过条目或静默修正等级。武器同步还在事务内锁定所属角色并检查神器槽引用；若删除仍被槽位引用的武器，则拒绝整单，不自动清槽。有效字段按原值写入和确认；没有权威配置的等级上限及对象目录不在此推测。

## 目录与配置

```
AxmolFighter-Server/
├── game/                 # Rust Cargo workspace
│   ├── gateway/          # 网关 + gateway.toml
│   ├── game/             # 游戏服 + game.toml（含数据库）
│   ├── town/             # 城镇服 + town.toml（gateway + 城镇同步 + Lua 源表）
│   ├── backend-framework/
│   ├── base/
│   └── protocol/
├── battle/               # C++ CMake 工程（battle_server）
│   └── config/battle.toml
├── run-*.ps1             # 单进程启动（battle 为单次构建运行）
├── watch-battle.ps1      # battle 守护：构建一次，非零退出时重启
├── start-stack.ps1       # 一键启 gateway+game+town（前台窗口看日志）
├── start-stack-bg.ps1    # 同上，后台启动
├── stop-stack.ps1        # 一键停栈
├── run-stack-common.ps1  # 启停归属登记、进程身份核对与窗口 worker
└── scripts/tests/        # 启停脚本的隔离替身用例
```

主要配置文件：[`game/gateway/gateway.toml`](game/gateway/gateway.toml)、[`game/game/game.toml`](game/game/game.toml)、[`game/town/town.toml`](game/town/town.toml)、[`battle/config/battle.toml`](battle/config/battle.toml)。

## 配置来源

配置有两个消费面，内容来自同一批源表：

- **game / town**：启动时通过 mlua 直接读取各自的 Lua 源表（`[tables] dir`，默认指向 `AxmolFighter-Config/table`）。重启服务后才会重新加载。
- **client / battle**：读取打包后的 `Content/mugen/config/config.bin`，校验 `schemaHash`。

修改 `AxmolFighter-Config/table/*.lua` 后，需运行 `AxmolFighter-Tools/config_converter/run_config_converter.ps1` 重新打包，并按改动范围重新构建 / 重启 client 与 battle；game / town 重启后加载新的 Lua 视图。当前 P0 有意不做运行时 schema 握手，因此只更新 `config.bin` 不会改变 game / town 的 Lua 视图，反之亦然。

## 内部认证

后端注册时通过 `ServerRegReq.auth_token` 与 gateway 的 `gateway.auth_token` 做常量时间比较，失败即断开。所有后端配置中的 token 必须一致。

- 环境变量 `AXMOL_INTERNAL_AUTH_TOKEN` 非空时覆盖 TOML 中的 `auth_token`。
- 环境变量显式设为空，或最终生效的 token 为空，均视为启动错误。
- 仓库中签入的 `axmol-dev-internal-token` 只用于本地开发，**不是部署密钥**；Rust 代码没有内置默认 token。
- 文档和配置中的数据库账号密码同样只用于开发环境。

## 本地启动

建议顺序：**先起 gateway**，再起 game / town / battle。game 需要 `game.toml` 里配置的 Postgres 可用；battle 需要可读的 `AxmolFighter-Client/Content`。

单独前台运行：

```powershell
cd AxmolFighter-Server
.\run-gateway.ps1
.\run-game.ps1
.\run-town.ps1
.\run-battle.ps1
# 可选：.\run-battle.ps1 config\battle_2.toml
```

`run-battle.ps1` 是单次构建并运行，进程退出后不会自动重启。需要守护时使用：

```powershell
.\watch-battle.ps1
```

`watch-battle.ps1` 只负责构建一次并在非零退出时重启；它不是 `start-stack` 的一部分。

一键拉起 / 关闭网关 + 游戏 + 城镇（**不含 battle**）：

```powershell
.\start-stack.ps1       # 默认：各开一个前台窗口，可实时看日志
.\start-stack-bg.ps1    # 后台拉起（无独立日志窗）
.\stop-stack.ps1        # 两种启动方式共用
```

battle 始终单独启动，需要几个进程就启动几个实例（各自使用不同的 `instance_id` 与配置文件）。

启停脚本用本目录的 `.run-stack.registry.json` 记录本栈实际服务进程的路径、PID 和启动时间；启动与登记共用文件锁。停止时按 town、game、gateway 顺序核对身份，仅停止可确认属于该次启动的进程，不按进程名清场。缺失、旧格式、损坏或身份无法核实的记录不会授权停止进程。旧版仅含 PID 的记录需人工核对；脚本不会自动认领正在运行的服务。窗口启动、跨进程文件锁和真实进程生命周期仍需在目标平台验证。
