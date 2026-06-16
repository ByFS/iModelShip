# CLI 使用

iModelShip 有两个二进制, 都通过环境变量配置, 具体取值见 README 的「配置」章节

## ims (调度器, 控制面)

```sh
ims serve [--port 8080]
```

- 多 agent 部署: 每个隔离网络各跑一个 ims-agent, 用不同的 `IMS_AGENT_ID`(如 `net-a` / `net-b`)区分; 任务提交时在 UI 下拉选择对应 agent, 该任务就只会被它领取
- 推荐流程: 调度器 Web "节点管理" 页为 net-a 生成凭据 → 复制显示的启动行 → 在源节点机器粘贴执行; 吊销凭据后该 agent 下一轮 claim 立即 401

- `--port`: HTTP 监听端口, 默认 `8080`
- 其余配置全部走环境变量: `IMS_MODEL_ROOT` `IMS_SOURCE_HOST` `IMS_SOURCE_USER` `IMS_SOURCE_PASS` `IMS_IDENTITY` `IMS_TARGET_ROOT` `IMS_DB_PATH` `IMS_MAX_RUNNING` `IMS_AGENT_TOKEN` `IMS_LEASE_SECS` `IMS_RETRY_LIMIT`
- 首次启动自动建库建表并写入默认管理员 `admin` / `admin` (Argon2id 哈希), 生产环境首次登录后立即改密
- systemd: `deploy/ims.service` (含 StateDirectory=/var/lib/ims, 对应默认 `IMS_DB_PATH`)

## ims-agent (传输代理, 数据面)

```sh
IMS_AGENT_TOKEN=<与调度器一致> ims-agent
```

- 无子命令, 全环境变量驱动, 启动即开始两个循环: 任务领取轮询 (默认 2s) 与模型目录采集上报 (默认 30s)
- 启动必填三项: `IMS_AGENT_TOKEN` (推荐从调度器 Web "节点管理" 页生成凭据, 明文只显示一次), `IMS_DISPATCHER_URL` (调度器地址, 如 `http://192.168.201.23:8080`), `IMS_MODEL_ROOT` (源节点模型权重目录, 如 `/data/models`); 缺任一项启动直接报错, 不带默认值静默跑错
- 兼容模式: 调度器从未生成过凭据时, 全局 `IMS_AGENT_TOKEN` 也可作 Bearer 启动; 生成过任何凭据后立即失效
- `IMS_AGENT_ID` 为该 agent 的身份标识(默认 `default`), 以 `x-ims-agent-id` 头随每个请求上报, 调度器首次接触时自动注册; 多网络部署时各 agent 必须唯一
- 模型目录采集双路径: 不配 `IMS_SOURCE_HOST` = agent 与源节点同机, 直接读本机 `IMS_MODEL_ROOT` (零 SSH, 零凭据); 仅当源节点是另一台机器时才配 `IMS_SOURCE_HOST` (+ 按需 `IMS_SOURCE_USER` `IMS_SOURCE_PASS`), 走 SSH 扫描; 模型判据为 "目录直接含至少一个文件", 平台层目录 (如 HuggingFace/ModelScope) 不当作模型, 三层 root/平台/作者/模型 布局可完整扫出
- 可选覆盖: `IMS_SOURCE_HOST` (仅远程源节点需要; 同机部署不配即走本地磁盘) `IMS_SOURCE_USER` `IMS_SOURCE_PASS` `IMS_IDENTITY` `IMS_TARGET_ROOT` (默认 `/data/models`) `IMS_MAX_RUNNING` `IMS_LEASE_SECS` `IMS_HEARTBEAT_SECS` `IMS_RETRY_LIMIT` `IMS_POLL_INTERVAL_SECS`
- systemd: `deploy/ims-agent.service`, 部署在源节点侧机器; 常驻配置走环境文件 `/etc/ims/ims-agent.env` (样例 `deploy/ims-agent.env.example`, 属主 root:ims, 权限 0640), unit 的 `ExecStartPre` 先跑 `ims-agent --validate-config`, 缺必填项时服务拒绝启动

## 健康检查

```sh
curl http://<ims>:8080/healthz   # -> ok
```

## 版本与构建

- `cargo build --release` 产出 `target/release/ims` 与 `target/release/ims-agent`
- 内嵌 `icheck` 静态二进制默认不随仓库分发, 按 README「内嵌 iCheck 二进制」章节自行构建放入 `embedded/` 后重新编译
