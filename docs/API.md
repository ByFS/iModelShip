# API 参考

两类接口: 管理面 REST (session cookie 认证) 与 agent 数据面 (`Bearer` 令牌认证)

约定: 时间戳为 Unix 秒; 状态串为 `queued` `connect` `transfer` `verify` `done`; 结果串为 `pass` `fail` `no_anchor` `skip`

## 管理面 REST

| 方法 | 路径 | 说明 | 认证 |
|---|---|---|---|
| POST | `/api/login` | `{"name","pass"}` 登录, 写 session cookie | 公开 |
| POST | `/api/logout` | 清除 session | session |
| GET | `/api/me` | 当前用户 `{id,name,role}` | session |
| POST | `/api/me/password` | 改自己的密码 | session |
| GET | `/api/users` | 用户列表 | admin |
| POST | `/api/users` | 建用户 | admin |
| DELETE | `/api/users/{id}` | 删用户 | admin |
| POST | `/api/users/{id}/role` | 改角色 | admin |
| GET | `/api/models` | 模型目录 (agent catalog 上报的缓存) | session |
| GET | `/api/status` | 队列状态 | session |
| GET | `/api/source-credential` | 源节点凭据 (密码脱敏) | session |
| POST | `/api/source-credential` | 保存源节点凭据 | session |
| POST | `/api/source-credential/test` | 实测凭据连通性 | session |
| GET | `/api/tasks` | 任务列表 | session |
| POST | `/api/tasks` | 创建任务, 见下 | session |
| GET | `/api/tasks/{id}` | 任务详情, 含模型与日志 | session |
| POST | `/api/tasks/{id}/cancel` | 取消任务 | session |

创建任务请求体:

```json
{
  "ip": "192.0.2.161",
  "user": "root",
  "pass": "secret",
  "keyless": false,
  "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct"}],
  "verify_map": {"Qwen/Qwen3-VL-2B-Instruct": true}
}
```

- `pass` 缺省且 `keyless=false` 时任务无目标凭据, 会被钉死并提示重新提交
- `verify_map` 为可选的按模型覆盖校验开关, 未列出的模型沿用 catalog 里的 `verify` 字段

SSE 流 `GET /api/events`, 事件名与载荷:

| 事件名 | 载荷 |
|---|---|
| `task` | `{"type":"task","id":1,"state":"transfer","progress":0.5,"speed":1024}` |
| `task` (终态) | `{"type":"task","id":1,"state":"done","result":"pass"}` |
| `log` | `{"type":"log","id":1,"line":"..."}` |
| `status` | `{"type":"status","running":1,"pending":2}` |

## agent 端点 (`Authorization: Bearer <IMS_AGENT_TOKEN>`)

| 方法 | 路径 | 请求 | 响应 |
|---|---|---|---|
| POST | `/api/agent/claim` | `{}` | 200 任务 / 204 无任务 |
| POST | `/api/agent/tasks/{id}/report` | report 报文 | 200 已应用或去重 / 409 已取消 |
| POST | `/api/agent/catalog` | catalog 报文 | 200 |

claim 响应 (任务时):

```json
{
  "id": 7,
  "generation": 3,
  "ip": "192.0.2.161",
  "user": "root",
  "pass": "secret",
  "keyless": false,
  "identity": null,
  "source_host": "127.0.0.1",
  "source_user": "root",
  "source_pass": null,
  "model_root": "/mnt/models",
  "target_root": "/data/models",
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
  "logs": ["rsync Qwen/Qwen3-VL-2B-Instruct"]
}
```

- `state`/`result` 缺省时沿用存量值; 终态 report 置 `done` 并清租约
- 旧 generation 或重复 seq → 200 (去重 ack), agent 继续执行; 只有 409 代表取消

catalog 报文:

```json
{
  "models": [{"author": "Qwen", "name": "Qwen3-VL-2B-Instruct", "size_bytes": 4, "files": 2, "anchored": true}],
  "source_ok": true
}
```

## 错误约定

- 认证失败: 401 `{"error": "..."}`
- 非法请求体: 422 (axum Json 拒绝)
- 无 agent 令牌配置时, 全部 agent 端点返回 401
