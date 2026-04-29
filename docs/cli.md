# CLI 使用

iModelShip 有两个二进制, 都通过环境变量配置, 具体取值见 README 的「配置」章节

## ims (调度器, 控制面)

```sh
ims serve [--port 8080]
```

- 多 agent 部署: 每个隔离网络各跑一个 ims-agent, 用不同的 `IMS_AGENT_ID`(如 `net-a` / `net-b`)区分; 任务提交时在 UI 下拉选择对应 agent, 该任务就只会被它领取
- 推荐流程: 调度器设置页为 net-a 生成凭据 → 复制显示的启动行 → 在源节点机器粘贴执行; 吊销凭据后该 agent 下一轮 claim 立即 401

- `--port`: HTTP 监听端口, 默认 `8080`
- 其余配置全部走环境变量: `IMS_MODEL_ROOT` `IMS_SOURCE_HOST` `IMS_SOURCE_USER` `IMS_SOURCE_PASS` `IMS_IDENTITY` `IMS_TARGET_ROOT` `IMS_DB_PATH` `IMS_MAX_RUNNING` `IMS_SECRET` `IMS_AGENT_TOKEN` `IMS_LEASE_SECS` `IMS_RETRY_LIMIT`
- 首次启动自动建库建表并写入默认管理员 `admin` / `admin` (Argon2id 哈希), 生产环境首次登录后立即改密
- systemd: `deploy/ims.service` (含 StateDirectory=/var/lib/ims, 对应默认 `IMS_DB_PATH`)

## ims-agent (传输代理, 数据面)

```sh
IMS_AGENT_TOKEN=<与调度器一致> ims-agent
```

- 无子命令, 全环境变量驱动, 启动即开始两个循环: 任务领取轮询 (默认 2s) 与模型目录采集上报 (默认 30s)
- `IMS_AGENT_TOKEN` 唯一必填: 推荐从调度器 Web 设置页 "Agent 凭据" 生成 (选绑定的 agent_id, 明文只显示一次), 用该值启动; 兼容模式: 从未生成过凭据的调度器也可直接用环境变量里的全局 token 启动, 但一旦生成了凭据, 全局 token 立即失效
- `IMS_AGENT_ID` 为该 agent 的身份标识(默认 `default`), 以 `x-ims-agent-id` 头随每个请求上报, 调度器首次接触时自动注册; 多网络部署时各 agent 必须唯一
- 可选覆盖: `IMS_DISPATCHER_URL` (默认 `http://127.0.0.1:8080`) `IMS_MODEL_ROOT` `IMS_SOURCE_HOST` `IMS_SOURCE_USER` `IMS_SOURCE_PASS` `IMS_IDENTITY` `IMS_TARGET_ROOT` `IMS_MAX_RUNNING` `IMS_LEASE_SECS` `IMS_HEARTBEAT_SECS` `IMS_RETRY_LIMIT` `IMS_POLL_INTERVAL_SECS`
- systemd: `deploy/ims-agent.service`, 部署在源节点侧机器

## 健康检查

```sh
curl http://<ims>:8080/healthz   # -> ok
```

## 版本与构建

- `cargo build --release` 产出 `target/release/ims` 与 `target/release/ims-agent`
- 内嵌 `icheck` 静态二进制默认不随仓库分发, 按 README「内嵌 iCheck 二进制」章节自行构建放入 `embedded/` 后重新编译
