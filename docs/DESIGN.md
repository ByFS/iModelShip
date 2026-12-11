# 设计文档

iModelShip 的总体架构与关键设计决策, 接口契约见 `docs/API.md`, 使用方式见 `docs/cli.md` 与 README

## 1. 拆分: 控制器 ims + 调度器 ims-agent

控制器 `ims` 不执行任何传输, 只做任务编排与状态机; 调度器 `ims-agent` 领取任务后, 从本机模型仓库目录与目标机之间建立直达数据通路

```mermaid
flowchart LR
    UI[浏览器 UI] -->|REST + SSE| IMS[控制器 ims]
    IMS -->|SQLite| DB[(ims.db)]
    AG[调度器 ims-agent] -->|claim 轮询| IMS
    AG -->|report / heartbeat / catalog| IMS
    AG -->|SSH 管理面| TGT[目标机]
    AG -->|rsync 从本机仓库直推 + icheck 上传| TGT
```

- 数据不经过控制器: ims-agent 从本机模型仓库目录直接 rsync 推向目标机, 控制器只看状态
- agent 零持久状态: 任务所需的全部上下文 (目标凭据, 模型清单, 校验开关) 都由 claim 响应携带, agent 重启不丢任务
- 认证两层: 管理面 REST 走 session cookie, agent 端点走 `Authorization: Bearer <IMS_AGENT_TOKEN>` 共享令牌

## 2. 任务状态机

```mermaid
stateDiagram-v2
    [*] --> queued: 提交
    queued --> connect: agent claim + 首条 report
    connect --> transfer: SSH 双链路打通, 临时钥注入
    transfer --> verify: rsync 完成
    verify --> done: 终态报告
    connect --> queued: 失败/租约过期, attempts < 上限
    transfer --> queued: 失败/租约过期
    verify --> queued: 失败/租约过期
    queued --> done: attempts 达上限
    done --> [*]
```

终态结果四选一: `success` (分发完成, 未请求校验) / `verified` (分发完成且校验通过) / `failed` (任一校验失败或重试耗尽) / `cancelled` (操作员取消, 不计入成功率)

终态 `failed` 附带 `fail_phase` (`connect` / `transfer` / `verify`): 标的是"任务死在哪个阶段"。verify 阶段的执行错误 (如 SSH "no exit status") 与真校验不过同标 `verify` — 徽章只标阶段, 原因由日志与 last_error 透出; 重试期间 phase 清零, 下一次尝试写自己的判定

## 3. claim/report 协议

- `POST /api/agent/claim`: 领走最旧的 `queued` 且租约为空的任务, 置租约 (`lease_expires_at = now + lease_secs`), generation +1
- `POST /api/agent/tasks/{id}/report`: 携带 `generation` + `seq`, 逐条原子应用
  - 旧 generation 或重复 seq 的报文返回 200 (Stale, 去重 ack), 不推进游标, 重试无害
  - 任务已 `done` 时返回 409, agent 收到即清理临时钥并放弃 (C7 取消语义)
  - 终态报告把状态置 `done` 并清租约, 不再续租
- 租约三保险: 心跳周期内任意 report 续租; `sweep_expired` 周期 (lease_secs/2) 把静默过期任务重新排队或在重试上限处判失败; claim 永远跳过租约未过期的任务


## 4. 多 agent 路由与注册

隔离网络场景: 每个网络一套调度器 ims-agent (模型仓库目录在它本机), 控制器跨网络统一编排

- 身份: 凭据绑定 agent_id, 认证中间件按凭据行注入请求身份 (自报 `x-ims-agent-id` 头仅展示, 不可伪造身份); claim/report/catalog 任意接触点自动 upsert 进 `agents` 表 (首次注册, 之后只刷 `last_seen`)
- 凭据: `agent_tokens` 表 (agent_id, token_hash UNIQUE, created_at, revoked_at), UI 生成/吊销; 明文只在创建响应出现一次; 认证走 SHA-256 + 内存缓存 (吊销时清缓存, 立即生效); 表里存在任何有效凭据时, 兼容的全局 `IMS_AGENT_TOKEN` 立即失效
- 路由: `tasks.requested_agent` 列, claim 的 SQL 谓词 `(requested_agent IS NULL OR requested_agent = 调用者)`; 提交任务时显式选 agent, 未选 = 任意 agent (单 agent 部署零变化)
- catalog: 按 agent 分键存储, `/api/models` 合并, 唯一键 = (platform, author, name) 三元组 — 同名不同源两行并存; 同键平局取最新上报, 秒级平局用单调插入序号破, 排序输出稳定。platform 同时是路径实体: agent 传输/校验路径 `仓库根/platform/author/name` (空 = 二层布局回退旧三段), task_models 落库行与 claim 报文都携带 platform
- 可观测: `GET /api/agents` 汇报每个 agent 的在线状态 (阈值 `max(lease_secs*2, 30)`), 模型数与源可达; UI 设置页渲染
- 边界: 路由不校验 agent 是否存在 (字符串直存), 指向不存在 agent 的任务会滞留队列, 由提交 UI 的下拉约束在正常操作下不可达

## 5. 去重与并发控制

- 游标 `report_seq` 单调递增, 同 seq 重复应用被丢弃; `generation` 在每次 claim 时递增, 旧尝试的迟到报文直接判 stale
- `requeue_task` 把 `report_seq` 归零: 新尝试从 seq=1 重启, 不被遗留游标吞掉首条报告
- 所有状态变更在同一把 `Mutex<Sqlite>` 下串行, claim 用事务避免两 agent 领同一任务

## 6. 目标机密钥注入 (SSH 管理面)

agent 用任务目标凭据登录一次, 注入一把带任务标记注释的临时公钥, 传输与校验走 rsync + ssh; 任务结束 (成功/失败/取消) 时按标记删除

注入脚本是单次 exec 的 POSIX shell 脚本, 三条硬性设计:

- 全程持 `flock` 锁, 锁文件永不 unlink: 删除锁文件会让第三方写入者锁定新 inode, 而第二个写入者还等在旧 inode 上, 造成双写竞争
- 存在性检查用 `grep -qxFf` 模式文件而不是进程替换 `<(...)` (bashism, dash/busybox ash 无法解析)
- 追加前用 `tail -c1` 守卫尾换行: `authorized_keys` 缺尾换行时, 直接追加会把最后一行与注入钥粘成一行

生成脚本的真实执行语义在 `tests/key_inject.rs` 里被 bash/dash/sh 逐字节断言, 而非只做子串断言

## 6.5 任务级落盘目录 (target_root)

落盘根目录的取值链: 任务提交时 "存放目录" 填了 (claim 随任务下发 `target_root`) > 调度器本机 `IMS_TARGET_ROOT` 默认值 (`/data/models`)

- 控制器只做透传: `tasks.target_root` 列存字符串, 校验绝对路径 (相对 422), claim 原样下发; 它不进任何持久配置, 也不影响其他任务
- agent 侧 `ExecContext` 构造时按上述链取值, 任务级 `Some` 覆盖本地默认, rsync 与 icheck 的目标路径全部从它派生
- 覆盖链三处断言: api 层 (落库与 claim 响应), worker 层 (钉了覆盖/留空回退), e2e fixture 全迁移

### SSH 通道诊断 (生产事故的教训)

"手动 ssh 正常但任务报 `ssh channel: no exit status`" 类问题的定位手段:

- `ims-agent --probe-ssh HOST USER` (加 `--full` 时连同生产临时钥注入+清理一起走): 用生产 russh 路径分步体检 (连接/认证/通道/退出码/输出), 与手动 OpenSSH 形成对照实验, 隔离 "目标机问题" 与 "agent 代码问题"
- `Ssh::exec` 的 no-exit-status 错误携带通道遗言: 终结消息类型 (Eof/Close) / 是否见过 ExitStatus / 已到货 stdout/stderr 字节数 / 命令原文; 该串进任务日志, 排障不再靠猜
- 设计边界: 探针复现 = agent 侧代码问题; 纯探针全绿但任务仍失败 = 故障在注入/rsync/write_file/icheck 环节, `--full` 可再排除注入, 继续用任务日志的遗言定位

## 7. 存储 (SQLite)

- `agents`: 注册 agent (agent_id, registered_at, last_seen), 任意接触点自动 upsert
- `tasks`: 任务主表, 含路由列 `requested_agent`, 含 lease/claim 扩展列 (`agent_id` `assigned_at` `lease_expires_at` `attempts` `generation` `report_seq`), 迁移逐列 ALTER, 重复列报错 (SQLITE_ERROR code 1) 视为已迁移
- `task_models` / `task_logs`: 模型清单与有序日志
- `users`: 账号与角色, 密码 Argon2id 哈希
- `source_credentials`: 表保留(历史数据不删), 但 API 已移除 — 数据腿完全本地化: 模型仓库目录永远在调度器本机, claim 只携带任务与目标机凭据, 仓库目录/落盘根目录/keyless 私钥全部是调度器自己的环境 (`IMS_MODEL_ROOT` / `IMS_TARGET_ROOT` / `IMS_IDENTITY`), 控制器不再持有任何仓库侧或身份凭据; 目标机密码不落盘, 只在控制器内存注册表里随任务生命周期存活, 控制器重启后孤儿任务拒绝被领取 (C14)

## 8. 已知边界与取舍

- 被领取但尚未发首条 report 的任务 (state 仍为 queued, 已持租约) 不在清扫器扫描范围内; 首条 report 紧跟 claim, 静默窗口小于一个租约周期, 接受
- 心跳 409 与 report 409 同语义: 停止执行, 清理密钥, 放弃任务

## 9. 数据分类与清理原则

库内数据分两类, 处置相反:

- 业务数据 (持久, 永不清): 任务与其模型清单, 任务日志, 用户账号 — 它们是平台的产出本身, 重启/升级/凭据变动都不触碰
- 痕迹 (启动即清 + 吊销即删): `agents` 注册行, `agent_tokens` 已吊销行, 孤儿 catalog 缓存条目 — 它们只描述"哪台机器此刻接得进来", 是可再生的运行时状态

触发时机:

- 启动清扫: `run()` 里 `seed_admin` 之前执行 `purge_traces()`, 单事务内先物理删除全部已吊销凭据行, 再判定存活凭据数 — 有存活凭据时只保留有凭据背书的 agents 行, 全无凭据 (纯 legacy 模式) 时 agents 全清; 顺序保证"吊销了最后一个凭据"不会让痕迹按 legacy 规则复活。活体 agent 在下一个 claim 周期内自动重新注册, 清扫无感
- 吊销即删: 吊销某 agent 最后一个有效凭据时, 同步物理删除该 agents 注册行与 catalog 缓存条目, 不留可被枚举的痕迹行
