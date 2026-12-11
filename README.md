# iModelShip

内网 LLM 权重分发与传输平台: 在隔离网络里, 调度器 `ims-agent` 把模型权重从本机**模型仓库目录**经 **rsync 直达传输**分发到目标机, 并用 **iCheck 锚点校验**保证完整性, 全程进度与结果在控制器网页可见

两个二进制: 控制器 **`ims`**(控制面, 纯任务编排与状态管理)与调度器 **`ims-agent`**(数据面, 领任务后从本机模型仓库目录向目标机 rsync 传输并执行校验)

## 架构

```mermaid
flowchart LR
    UI[浏览器 UI] <-->|REST + SSE| IMS[控制器 ims<br>任务队列 + SQLite]
    subgraph N1[网络 A]
        AG1[调度器 ims-agent 1] -->|读仓库| SRC1[模型仓库 A]
        AG1 -->|SSH 管理面<br>临时钥 + icheck| T1[目标机器 X]
        SRC1 -->|rsync 数据面直达| T1
    end
    subgraph N2[网络 B]
        AG2[调度器 ims-agent 2] -->|读仓库| SRC2[模型仓库 B]
        AG2 -->|SSH 管理面<br>临时钥 + icheck| T2[目标机器 Y]
        SRC2 -->|rsync 数据面直达| T2
    end
    IMS <-->|claim / report / 心跳<br>Bearer token| AG1
    IMS <-->|claim / report / 心跳<br>Bearer token| AG2
```

- 控制面: `ims` 只做任务编排与状态机(claim 领取 / report 应用 / 租约与重试), 不再执行任何传输
- 数据面: `ims-agent` 领取任务后, SSH 登录目标机注入一把临时公钥, 再用 rsync 从**本机模型仓库目录直达目标机**推数据(数据不经过控制器)
- 校验面: `ims-agent` 把内嵌的 `icheck` 二进制推到目标机临时目录原地执行 `icheck verify`, 按退出码与报告判定结果
- 取消与回收: `ims` 取消任务后, 代理的下一次 report 收到 409 即删除目标机上的临时钥再放弃任务；代理执行期持续发心跳续租, 心跳 409 同样触发清理
- 前端: `static/index.html`, REST + SSE(EventSource), 模型目录来自代理上报的 catalog 缓存

## 功能特性

- 网页 + REST API + 任务队列 + SQLite, 控制面 `ims` 与数据面 `ims-agent` 分离部署
- pull 模型任务队列: 代理 claim 领取, `IMS_MAX_RUNNING` 并发门控, report 状态机(generation/seq 去重, 租约心跳续期)
- SSH 执行与临时钥注入/清理(`authorized_keys` 单 exec flock 原子写, 按标记行精确删除)
- rsync 直达传输 + `--info=progress2` 进度解析, 进度经 report 流向调度器与前端
- iCheck 锚点校验: 内嵌二进制推送, 原地执行, 报告解析(`--json` 与人类可读两种)
- 用户与角色: `admin` / `user`, Argon2id 口令散列, 私有 cookie 会话
- keyless 免密登录: 目标机免密, 代理经 `IMS_IDENTITY` 私钥直连目标机(无需目标机密码)
- 调度器 catalog 循环: 每 30s 枚举本机模型仓库并上报, 仓库不可达时上报 `source_ok=false`
- 多 agent 支持: 每个隔离网络一套 `ims-agent`(`IMS_AGENT_ID` 区分), 任务提交时显式选 agent, claim 只发给匹配 agent; catalog 按 agent 分键合并展示
- Agent 凭据管理: 每个凭据绑定一个 agent_id, Web 节点管理页生成/吊销; 明文只在生成时显示一次, 库里只存 SHA-256; 生成过凭据后全局共享 token 失效

## 目录结构

```text
src/
  agent/      ims-agent 侧模块 (config / client / catalog / exec / worker)
  bin/        ims-agent 二进制入口
  api/        REST 接口(auth / events / models / source / tasks / agent_api)
  exec/       SSH 连接, 临时钥注入(russh)
  transfer/   rsync 执行与进度解析
  icheck/     校验二进制内嵌与报告解析
  queue/      控制器侧 claim/report 状态机 (dispatch) 与队列前端 (runner)
  store/      SQLite schema 与 CRUD
  state.rs    AppState / catalog 缓存
  auth.rs     Argon2id 口令散列
  embedded.rs rust-embed 内嵌前端与 icheck 二进制
static/       Web 前端(index.html)
deploy/       systemd 单元(ims.service / ims-agent.service)
docs/         设计/接口/CLI/工作流文档
tests/        集成测试
```

## 快速开始

需要 Rust(stable, rustup 安装)

```sh
# 构建两个二进制(动态链接, 与构建机 glibc 绑定, 适合构建机与目标机同发行版)
cargo build --release
# 产出 target/release/ims 与 target/release/ims-agent

# 分发到任意 Linux 推荐 musl 静态构建(零 libc 依赖, 交叉拷贝即用)
# 需要 rustup target add x86_64-unknown-linux-musl 与 musl-gcc
cargo build --release --target x86_64-unknown-linux-musl
# 产出 target/x86_64-unknown-linux-musl/release/{ims,ims-agent}

# 运行控制器(默认监听 :8080)
# 普通用户前台试跑时默认数据库路径 /var/lib/ims 不可写, 会直接报错;
# 用 IMS_DB_PATH 指向当前用户可写的路径:
IMS_DB_PATH=./ims.db ./target/release/ims serve

# 指定端口
./target/release/ims serve --port 8081

# 在调度器机器运行 ims-agent(env 驱动, 无子命令; 模型仓库目录默认在本机)
IMS_DISPATCHER_URL=http://ims.internal:8080 IMS_AGENT_TOKEN=... \
  ./target/release/ims-agent

# 健康检查
curl http://127.0.0.1:8080/healthz   # -> ok
```

首次启动在用户表为空时播种 `admin` 管理员: 优先读取 `IMS_ADMIN_PASSWORD` 环境变量, 未设置时随机生成 24 字符口令并在启动日志 (stderr) 中只显示一次, 登录后请立即修改; 正式部署用 systemd (`deploy/ims.service`, StateDirectory 提供 /var/lib/ims) 时不需要改 `IMS_DB_PATH`

## 配置

配置按二进制分节; 环境变量覆盖默认值 (systemd 环境文件驱动)

### 控制器 (ims serve)

| 环境变量 | 默认值 | 说明 |
|---|---|---|
| `--port` | `8080` | HTTP 监听端口(仅 CLI 参数) |
| `IMS_DB_PATH` | `/var/lib/ims/ims.db` | SQLite 数据文件路径 |
| `IMS_ADMIN_PASSWORD` | — | 首次启动 (用户表为空) 播种 admin 的口令; 未设置时随机生成并在启动日志中只显示一次 |
| `IMS_AGENT_TOKEN` | — | 兼容共享令牌: 仅当从未在 Web 生成过任何 agent 凭据时生效; 生成过即失效 |
| `IMS_LEASE_SECS` | `60` | claim 租约时长(秒) |
| `IMS_RETRY_LIMIT` | `3` | 失败重试上限 |

### 调度器 (ims-agent)

| 环境变量 | 默认值 | 说明 |
|---|---|---|
| `IMS_DISPATCHER_URL` | `http://127.0.0.1:8080` | 控制器地址 |
| `IMS_AGENT_TOKEN` | — (必填) | 接入凭据: 从控制器 Web "节点管理"页生成后填入 |
| `IMS_AGENT_ID` | `default` | agent 身份标识: 每个隔离网络部署一个 agent 时各自唯一, 任务提交可指定路由到该 agent |
| `IMS_POLL_INTERVAL` | `2` | claim 轮询间隔(秒) |
| `IMS_HEARTBEAT_SECS` | `20` | 心跳间隔(秒), 必须小于租约时长 |
| `IMS_MAX_RUNNING` | `2` | 并发任务数上限 |
| `IMS_RETRY_LIMIT` | `3` | 与控制器一致的重试上限 |
| `IMS_SOURCE_HOST` | — (不配) | 仅仓库目录在另一台机器时需要: 配置后 catalog 走 SSH 扫描; 不配 = 仓库在本机, 直接读 `IMS_MODEL_ROOT`, 零 SSH 零凭据 |
| `IMS_SOURCE_USER` | `root` | 仓库所在机器的 SSH 用户(仅 `IMS_SOURCE_HOST` 配置时使用) |
| `IMS_SOURCE_PASS` | — | 仓库所在机器的 SSH 密码(仅 `IMS_SOURCE_HOST` 配置时使用) |
| `IMS_IDENTITY` | — | keyless 目标机私钥路径(调度器本机持有, keyless 任务执行时直连目标机) |
| `IMS_MODEL_ROOT` | — (必填) | 本机模型仓库目录, catalog 枚举与 rsync 传输的读取起点 |
| `IMS_TARGET_ROOT` | `/data/models` | 目标机落盘默认根; 任务提交时填了 "存放目录" 则被任务级值覆盖 |

CLI 诊断: `ims-agent --probe-ssh HOST USER --pass IMS_PW [--full]` 用生产 russh 路径对单台目标机分步体检 (`--full` 额外走一遍生产临时钥注入+清理), 详见 docs/cli.md

## API 概览

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/` | 前端页面 |
| GET | `/healthz` | 健康检查 |
| POST | `/api/login` | 登录 |
| POST | `/api/logout` | 登出 |
| GET | `/api/me` | 当前用户 |
| POST | `/api/me/password` | 修改密码 |
| GET/POST | `/api/users` | 用户列表 / 新建用户 |
| DELETE | `/api/users/{id}` | 删除用户 |
| POST | `/api/users/{id}/role` | 修改角色 |
| GET | `/api/models` | 模型目录(全部 agent catalog 合并视图) |
| GET | `/api/agents` | 已注册 agent 列表(在线状态 / 模型数 / 源可达) |
| GET/POST | `/api/agent-tokens` | 凭据列表 / 生成凭据(明文仅创建响应可见一次) |
| POST | `/api/agent-tokens/{id}/revoke` | 吊销凭据(立即生效) |
| GET | `/api/status` | 控制器/队列/模型仓库在线状态 |
| GET/POST | `/api/tasks` | 任务列表 / 创建任务 |
| GET | `/api/tasks/{id}` | 任务详情 |
| POST | `/api/tasks/{id}/cancel` | 取消任务(在途代理下次 report 收 409 后清理) |
| GET | `/api/events` | SSE 事件流 |

### 代理端点(Bearer token, `/api/agent/*`)

| 方法 | 路径 | 说明 |
|---|---|---|
| POST | `/api/agent/claim` | 领取任务(200 带 Claimed / 204 无任务) |
| POST | `/api/agent/tasks/{id}/report` | 上报状态/进度/心跳/终态(200 应用 / 409 冲突) |
| POST | `/api/agent/catalog` | 上报模型目录与源可达性 |

除登录/健康检查外, 接口需要登录会话(私有 cookie)；用户管理接口仅 `admin` 可用

## 部署

见 `deploy/ims.service` 与 `deploy/ims-agent.service`:

- 控制器二进制 `/usr/local/bin/ims`, 环境文件 `/etc/ims/ims.env`
- 调度器二进制 `/usr/local/bin/ims-agent`(部署在模型仓库所在机器), 环境文件 `/etc/ims/ims-agent.env`
- 环境文件样例入库: `deploy/ims.env.example` 与 `deploy/ims-agent.env.example`, 拷去改值即可; 文件含凭据, 属主 `root:ims`, 权限 `0640`
- 代理启动预检: unit 的 `ExecStartPre` 先跑 `ims-agent --validate-config`, 环境文件缺必填项(令牌/控制器地址/模型目录)时服务拒绝启动而不是进入重启循环
- 数据目录 `/var/lib/ims`(`StateDirectory=ims` 自动创建, 仅控制器写)
- 以非 root 用户 `ims` 运行, 带 systemd 加固

```sh
# 控制器
sudo useradd -r ims 2>/dev/null
sudo install -m 0755 target/x86_64-unknown-linux-musl/release/ims /usr/local/bin/ims
sudo install -m 0644 deploy/ims.service /etc/systemd/system/ims.service
sudo mkdir -p /etc/ims && sudo install -o root -g ims -m 0640 deploy/ims.env.example /etc/ims/ims.env
# 编辑 /etc/ims/ims.env 填入 IMS_AGENT_TOKEN 等值, 然后:
sudo systemctl daemon-reload && sudo systemctl enable --now ims

# 调度器 ims-agent(模型仓库所在机器)
sudo useradd -r ims 2>/dev/null
sudo install -m 0755 target/x86_64-unknown-linux-musl/release/ims-agent /usr/local/bin/ims-agent
sudo install -m 0644 deploy/ims-agent.service /etc/systemd/system/ims-agent.service
sudo mkdir -p /etc/ims && sudo install -o root -g ims -m 0640 deploy/ims-agent.env.example /etc/ims/ims-agent.env
# 在控制器 Web "节点管理" 页生成凭据, 把值填进 /etc/ims/ims-agent.env 的
# IMS_AGENT_TOKEN, 并按机器改 IMS_DISPATCHER_URL / IMS_MODEL_ROOT / IMS_AGENT_ID, 然后:
sudo systemctl daemon-reload && sudo systemctl enable --now ims-agent
# 配置缺漏时启动会被 ExecStartPre 拦下, journalctl -u ims-agent -e 看缺哪项
```

> 跨 glibc 目标机部署时, 用 musl 静态构建:
> `cargo build --release --target x86_64-unknown-linux-musl`
> (上文 install 路径已按 musl 产物写)
## 内嵌 iCheck 二进制

`embedded/icheck-x86_64` 是 iCheck 仓库的构建产物(git-ignored), 需从 `/data/iCheck` 构建后放入:

```sh
cd /data/iCheck && cargo build --release --target x86_64-unknown-linux-musl
cp target/x86_64-unknown-linux-musl/release/icheck /data/iModelShip/embedded/icheck-x86_64
```

> `embedded/icheck-x86_64` 与 `embedded/icheck-aarch64` 都是可选的构建产物: 缺哪个, `build.rs` 就用空占位, 运行时校验到对应架构时才报"缺二进制"

## 测试

```sh
cargo test
```

当前 171 个测试全绿 (config / store / runner / dispatch / key_inject / progress / progress_stream / api / auth / frontend / verify_report / agent_client / agent_worker / agent_e2e / agent_catalog / agent_unauthorized / catalog, 含 claim/report 状态机, worker 分段执行/心跳/409 清理/失败阶段标注/全链路 e2e 与 SSH 探针参数解析)

## 文档

- 使用方式: [docs/cli.md](docs/cli.md)
- 设计: [docs/DESIGN.md](docs/DESIGN.md)
- 接口: [docs/API.md](docs/API.md)
- 规范与工作流: [docs/WORKFLOW.md](docs/WORKFLOW.md)


## License

[GPL-3.0-or-later](LICENSE)
