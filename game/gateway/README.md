# gateway

gateway 是客户端唯一入口，也是所有后端服务的注册与路由点。实现为 Rust TCP 网关，配置见 [`gateway.toml`](gateway.toml)。

## 职责

- 监听 `client_listen`（默认 `0.0.0.0:17000`）接受客户端连接。
- 监听 `internal_listen`（默认 `127.0.0.1:17100`）接受 game / battle / town 注册。
- 帧头按大端序编码。客户端帧头为 `len:u32 cmd:u8 msg_id:u16 serial:i32 compression:u8`（12 字节），后端帧头追加 `session_id:u32`（16 字节）。`len` 包含帧头。gateway 按 `msg_id` 路由，`serial` 区分请求、响应和推送。
- 两种帧的 `compression` 均在偏移 11（从 0 起算）。当前只发送和接收 `0`，表示不压缩。非零值在[共享编解码器](../backend-framework/src/codec.rs)中被拒绝。各服务与客户端需同时更新。
- 每帧最多 1 MiB。发给网关的控制载荷最多 1,048,564 字节。业务载荷最多 1,048,560 字节，添加会话号后超限时只关闭违规客户端。服务间转发另计内层帧、转发消息及外层头。重写路由后超限的请求通过网关错误 413 结束，不向目标写入超长帧。
- 维护客户端会话与后端实例的绑定。客户端业务消息固定路由到当前唯一的 game；battle / town 必须先由 game 把会话绑定到具体实例，未绑定的客户端消息不会转发。
- gateway 是**单点故障源（SPOF）**，同时只支持一个 game 和一个 town；battle 可以有多个实例。
- 当前只使用 TCP。gateway 没有启用 TLS、KCP 或 UDP，客户端也不应假设这些传输可用。

## 配置

```toml
[gateway]
client_listen = "0.0.0.0:17000"
internal_listen = "127.0.0.1:17100"
auth_token = "axmol-dev-internal-token"

[[route]]
service_id = 0
range = [1, 19999]
require_binding = false

[[route]]
service_id = 1
range = [20000, 29999]
require_binding = true

[[route]]
service_id = 2
range = [30000, 39999]
require_binding = true
```

- `client_listen` 是客户端入口；`internal_listen` 只给同机后端连接，默认不对外暴露，跨机部署时应显式改为内网地址。
- `route` 表按 `msg_id` 范围指定 `service_id`。game 的 `require_binding = false`，客户端业务消息直接进入 game；battle / town 为 `true`，必须先完成会话绑定。
- game↔battle（`60000–60999`）和 game↔town（`61000–61999`）是服务间内部协议，不参与客户端消息的 `msg_id` 路由。
- `client_auth_timeout_secs` 可选，默认 30 秒。

## 注册认证

后端注册时携带 `ServerRegReq.auth_token`，gateway 与 `gateway.auth_token` 做常量时间比较；不匹配会返回注册失败并断开该内部连接。能连上 `17100` 并不代表可以注册。

- `AXMOL_INTERNAL_AUTH_TOKEN` 非空时覆盖 TOML 中的 `auth_token`。
- 环境变量显式设为空，或最终生效的 token 为空，启动直接失败。
- 签入的 `axmol-dev-internal-token` 仅用于本地开发，不是部署密钥。Rust 代码没有内置默认 token。
- 数据库等文档 / 配置中的凭据同样只用于开发环境。

## 失败与关闭

- `client_listen` 或 `internal_listen` 的 bind / accept 失败是致命错误，进程以非零码退出，不会只记录日志后继续运行。
- 收到正常的终止信号（Ctrl+C / SIGTERM）时停止接入并正常退出。
- 配置加载失败、token 为空、路由范围非法等启动校验错误同样以非零码退出。

## 本地启动

gateway 最先启动：

```powershell
cd AxmolFighter-Server
.\run-gateway.ps1
# 等价于在 game/ 下执行：
# cargo run -p gateway -- gateway/gateway.toml
```

`start-stack.ps1` / `start-stack-bg.ps1` 也会先启动 gateway，再启动 game / town；它们不包含 battle。
