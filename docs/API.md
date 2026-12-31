# API 参考

两类接口: 管理面 REST (session cookie 认证) 与 agent 数据面 (`Bearer` 令牌认证)

agent 认证: 所有 `/api/agent/*` 请求带 `Authorization: Bearer <凭据>`; 凭据从 `POST /api/agent-tokens` 生成, 绑定一个 agent_id, 认证后调度器按**凭据绑定的身份**注册与路由 (自报的 `x-ims-agent-id` 头仅展示用, 不参与鉴权)。兼容: 调度器从未生成过凭据时, 全局 `IMS_AGENT_TOKEN` 仍可作为 Bearer 使用; 生成过任何凭据后立即失效

约定: 时间戳为 Unix 秒; 状态串为 `queued` `connect` `transfer` `verify` `done`; 结果串为 `success` (分发成功, 未请求校验) `verified` (分发成功且校验通过) `failed` (失败, 配合 `fail_phase` 标明阶段) `cancelled` (操作员取消)

## 管理面 REST

| 方法 | 路径 | 说明 | 认证 |
|---|---|---|---|
| POST | `/api/login` | `{"name","pass"}` 登录, 写 session cookie | 公开 |
| POST | `/api/logout` | 清除 session | session |
| GET | `/api/agents` | 已注册 agent 列表 | session |
| GET/POST | `/api/agent-tokens` | 凭据列表(无敏感字段) / 生成凭据 | session |
| POST | `/api/agent-tokens/{id}/revoke` | 吊销凭据 | session |
| DELETE | `/api/agent-tokens/{id}` | 删除已吊销的凭据行 | session |
| GET | `/api/me` | 当前用户 `{id,name,role}` | session |
| POST | `/api/me/password` | 改自己的密码 | session |
| GET | `/api/users` | 用户列表 | admin |
| POST | `/api/users` | 建用户 | admin |
| DELETE | `/api/users/{id}` | 删用户 | admin |
| POST | `/api/users/{id}/role` | 改角色 | admin |
| GET | `/api/models` | 模型目录 (全部 agent catalog 的合并视图), 每行含派生的 `dispatch_count` + `last_dispatch_at` (调度热度画像, 尝试口径) | session |
| GET | `/api/models/{author}/{name}/history` | 该模型的全部历史任务, 按 `created_at` 倒序; 空结果返回 `[]` | session |
| GET | `/api/status` | 队列状态 | session |
| GET | `/api/tasks` | 任务列表, 每行含 `last_error` (失败原因摘要: 最新一条含 fail/error 的日志行, 无则取最新日志, 无日志为 null), `total_bytes` (任务模型大小总和) 与 `agent_id` (实际领取任务的调度器 id; 未领取或重新排队为 null; `agent` 仍是提交时的路由偏好) | session |
| POST | `/api/tasks` | 创建任务, 见下 | session |
| GET | `/api/tasks/{id}` | 任务详情, 含模型与日志, 行内 `total_bytes` 为任务模型大小总和 (进度行另有 `transferred` 与 `speed`); `agent_id` 为实际领取任务的调度器 id (未领取或重新排队为 null) | session |
| POST | `/api/tasks/{id}/cancel` | 取消任务 | session |
| DELETE | `/api/tasks/{id}` | 删除终态任务 (仅 `state=done`; 非终态 409, 不存在 404), 物理删除任务行与其模型/日志行; 成功 204 | session |
| POST | `/api/tasks/prune` | 请求 `{"scope":"done"}` 批量删除全部终态任务, 返回 200 `{"deleted": N}`; 未知 scope 422; 删除后广播 status 事件让其他面板刷新 | session |

创建任务请求体 (成功返回 201 `{"id": ...}`):

```json
{
  "ip": "192.0.2.161",
  "user": "root",
  "pass": "secret",
  "keyless": false,
  "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct"}],
  "verify_map": {"Qwen/Qwen3-VL-2B-Instruct": true},
  "agent": "net-a",
  "target_root": "/data/weights"
}
```

- `pass` 缺省且 `keyless=false` 时任务无目标凭据, 会被钉死并提示重新提交
- `verify_map` 为可选的按模型覆盖校验开关, 未列出的模型沿用 catalog 里的 `verify` 字段
- `agent` 可选: 指定该任务只能被对应 `IMS_AGENT_ID` 的代理领取; 缺省或空串时任意代理可领
- `target_root` 可选: 本任务的落盘根目录, 必须是绝对路径, 相对路径返回 422; 缺省或空串 = 领取它的调度器自己的 `IMS_TARGET_ROOT` 默认; 该值随 claim 下发给执行该任务的调度器

`GET /api/agents` 响应示例:

```json
[{"agent": "net-a", "registered_at": 1796272409, "last_seen": 1796272439,
  "online": true, "models": 12, "source_ok": true}]
```

`online` 判定: `last_seen` 距今不超过 `max(lease_secs*2, 30)` 秒

`POST /api/agent-tokens` 请求 `{"agent_id": "net-a"}`, 响应 201:

```json
{"row_id": 7, "agent_id": "net-a", "token": "ims_<43字符base64url>"}
```

- `token` 明文仅此一次可见, 库中只存 SHA-256 哈希; 列表端点只返回 `row_id` `agent_id` `created_at` `revoked_at`
- revoke 返回 204 并同时清掉认证缓存, 被吊销凭据的下一轮请求立即 401; 重复吊销或不存在的 id 返回 404
- DELETE 物理删除凭据行, 只允许作用于已吊销的行 (有效凭据先 revoke, 否则 409), 删除后该 agent 的历史吊销记录从列表消失
- `/api/agents` 每行新增 `last_ip`: agent 最近一次连接的 socket 地址 (取自 ConnectInfo, 无记录时为 null)

`GET /api/models/{author}/{name}/history` 响应示例 (该模型出现过的全部任务, 按 `created_at` 倒序; 从未分发过的模型返回 `[]`):

```json
[{"id": 12, "ip": "192.0.2.161", "state": "done", "result": "verified",
  "created_at": 1796272409, "finished_at": 1796272479}]
```

SSE 流 `GET /api/events`, 事件名与载荷:

| 事件名 | 载荷 |
|---|---|
| `task` | `{"type":"task","id":1,"state":"transfer","progress":0.5,"speed":1024}` |
| `task` (终态) | `{"type":"task","id":1,"state":"done","result":"verified"}` |
| `log` | `{"type":"log","id":1,"line":"..."}` |
| `status` | `{"type":"status","running":1,"pending":2}` |

## agent 端点 (`Authorization: Bearer <IMS_AGENT_TOKEN>`)
| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| POST | `/api/agent/claim` | `{}` | 200 任务 / 204 无任务 |
| POST | `/api/agent/tasks/{id}/report` | report 报文 | 200 已应用或去重 / 409 已取消 |
| POST | `/api/agent/catalog` | catalog 报文 | 200 |

claim 只会返回「未指定 agent」或「requested_agent 与请求头 `x-ims-agent-id` 相同」的任务; 每次成功 claim 同时刷新该 agent 的 `last_seen`

claim 响应携带控制器独知的信息 (任务, 目标机凭据, 路由) 外加一个例外: 任务级 `target_root` (提交者钉了就下发, 没钉为 null)。模型仓库目录与 keyless 私钥仍是调度器本机自己的环境 (`IMS_MODEL_ROOT` / `IMS_IDENTITY`), 控制器不下发任何仓库侧或身份配置

claim 响应 (任务时):

```json
{
  "id": 7,
  "generation": 3,
  "ip": "192.0.2.161",
  "user": "root",
  "pass": "secret",
  "keyless": false,
  "agent": "net-a",
  "target_root": null,
  "models": [{
    "author": "Qwen", "name": "Qwen3-VL-2B-Instruct",
    "size_bytes": 4, "files": 2, "anchored": true, "verify": true
  }]
}
```

report 报文 (每次尝试内 `seq` 从 1 单调递增):

```json
{
  "generation": 3,
  "seq": 4,
  "state": "transfer",
  "result": null,
  "progress": 0.5,
  "speed": 1024,
  "transferred": 4096,
  "phase": null,
  "logs": ["rsync Qwen/Qwen3-VL-2B-Instruct"]
}
```

- `state`/`result` 缺省时沿用存量值; 终态 report 置 `done` 并清租约
- 旧 generation 或重复 seq → 200 (去重 ack), agent 继续执行; 只有 409 代表取消
- `phase` 只随 Fail 出现 (`connect`/`transfer`/`verify`): 标任务死在哪个阶段, 落库为 `tasks.fail_phase`, 列表与详情行以 `fail_phase` 暴露, 看板徽章按它显示"连接失败/传输失败/校验失败"; 无 phase 的旧失败任务回退显示"校验失败"
- `logs` 每行统一 `LEVEL message key=value ...` 格式 (`LEVEL` ∈ `INFO|WARN|ERROR`), 行内不带时间戳 — 控制器落库 `ts`, 前端据此渲染时间与配色; 含空格的 value 用双引号包裹 (如 `detail="rsync exit 11: ..."`); 人类可读 size/rate 用 1024 进制 (如 `size=17.6GB`, `avg=57.1MB/s`); 事件示例: `INFO connect target=root@192.0.2.161`, `INFO transfer start model=Qwen/Qwen3-VL-2B-Instruct size=4B files=2 dst=/data/models/Qwen/Qwen3-VL-2B-Instruct`, `INFO transfer done model=... size=4B elapsed=0.4s avg=10.0B/s`, `INFO verify pass model=... files=2`, `INFO finished result=verified transferred=4B elapsed=0.6s`
catalog 报文 (agent 侧枚举的模型行; `platform` = 仓库根下第一层子目录名 — 三层布局 (如 HuggingFace/ModelScope) 报平台名, 二层布局与 author 同名, 归档区报自己的名字; 旧版 agent 报文缺该字段解析为空串, `/api/models` 原样透传):

```json
{
  "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct", "size_bytes": 4, "files": 2, "anchored": true, "platform": "HuggingFace"}],
  "source_ok": true
}
```

每个 agent 的报文按 `x-ims-agent-id` 分行存储, 互不覆盖; `/api/models` 返回全部 agent 的合并视图, 合并键 = (platform, author, name) 三元组 — 同名不同源两行并存; `platform` 是路径实体: agent 传输/校验路径为 `仓库根/platform/author/name` (空 platform 回退 `仓库根/author/name` 旧三段); 提交任务的 `models[]` 可带 `platform`, `verify_map` 键有 platform 时为 `platform/author/name`; history 寻址 `?platform=P` 按三元组分离。每行另附派生调度画像 `dispatch_count` 与 `last_dispatch_at`: 尝试口径 = 任务创建即算 (所有终态/在跑/取消都计), 从 `task_models` JOIN `tasks` 按 (platform, author, name) 三元组 GROUP BY 实时派生 (同名双源各自成行), 不落任何存储; 账本从未见过的模型报 0/null

## 错误约定

- 认证失败: 401 `{"error": "..."}`
- 非法请求体: 422 (axum Json 拒绝)
- 无 agent 令牌配置时, 全部 agent 端点返回 401
