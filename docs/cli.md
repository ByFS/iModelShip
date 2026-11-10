# CLI 使用

iModelShip 有两个二进制, 都通过环境变量配置, 具体取值见 README 的「配置」章节

## ims (控制器, 控制面)

```sh
ims serve [--port 8080]
```

- 多 agent 部署: 每个隔离网络各跑一个 ims-agent, 用不同的 `IMS_AGENT_ID`(如 `net-a` / `net-b`)区分; 任务提交时在 UI 下拉选择对应 agent, 该任务就只会被它领取
- 推荐流程: 控制器 Web "节点管理" 页为 net-a 生成凭据 → 复制显示的启动行 → 在调度器机器粘贴执行; 吊销凭据后该调度器下一轮 claim 立即 401

- `--port`: HTTP 监听端口, 默认 `8080`
- 其余配置走环境变量: `IMS_DB_PATH` `IMS_LEASE_SECS` `IMS_RETRY_LIMIT` (各自语义与默认值见 `ims serve --help`); 控制器不再持有任何仓库/身份/落盘配置 (`IMS_MODEL_ROOT` `IMS_SOURCE_*` `IMS_IDENTITY` `IMS_TARGET_ROOT` `IMS_MAX_RUNNING` 全部在调度器侧生效, 控制器侧解析已移除)
- 日志: `RUST_LOG` 控制 (默认 `info`, 事件见下); 排障时可 `RUST_LOG=debug` 看 SSH 通道诊断
- 首次启动自动建库建表并写入默认管理员 `admin` / `admin` (Argon2id 哈希), 生产环境首次登录后立即改密
- systemd: `deploy/ims.service` (含 StateDirectory=/var/lib/ims, 对应默认 `IMS_DB_PATH`)

## ims-agent (调度器, 数据面)

```sh
IMS_AGENT_TOKEN=<从节点管理页生成> ims-agent
```

- 运行模式 (三选一):
  - `ims-agent`: 正常运行, 启动即开始两个循环
  - `ims-agent --validate-config`: 校验环境变量后退出 (systemd `ExecStartPre` 用), 缺必填项 exit 1 并在 stderr 指出缺哪个
  - `ims-agent --probe-ssh HOST USER [旗标]`: 诊断模式, 用与生产完全相同的 russh 代码路径对单台目标机分步执行并打印每步结果; 用于手动 `ssh` 正常但分发任务失败时定位差异
- 启动即开始两个循环: 任务领取轮询 (默认 2s) 与模型目录采集上报 (默认 30s)
- 启动必填三项: `IMS_AGENT_TOKEN` (推荐从控制器 Web "节点管理" 页生成凭据, 明文只显示一次), `IMS_DISPATCHER_URL` (控制器地址, 如 `http://192.0.2.10:8080`), `IMS_MODEL_ROOT` (本机模型仓库目录, 如 `/data/models`); 缺任一项启动直接报错, 不带默认值静默跑错
- 兼容模式: 控制器从未生成过凭据时, 全局 `IMS_AGENT_TOKEN` 也可作 Bearer 启动 (须与控制器侧一致); 生成过任何凭据后立即失效
- `IMS_AGENT_ID` 为该 agent 的身份标识(默认 `default`), 以 `x-ims-agent-id` 头随每个请求上报, 控制器首次接触时自动注册; 多网络部署时各 agent 必须唯一
- 模型目录采集双路径: 不配 `IMS_SOURCE_HOST` = 模型仓库就在调度器本机, 直接读 `IMS_MODEL_ROOT` (零 SSH, 零凭据); 仅当仓库目录在另一台机器上时才配 `IMS_SOURCE_HOST` (+ 按需 `IMS_SOURCE_USER` `IMS_SOURCE_PASS`), 走 SSH 扫描; 模型判据为 "目录直接含至少一个文件", 平台层目录 (如 HuggingFace/ModelScope) 不当作模型, 三层 root/平台/作者/模型 布局可完整扫出
- catalog 节奏: 启动立即推一次; 推送失败且从未成功过时以 2s 快重试 (控制器可能还在启动), 成功过一次后失败回到 30s 周期 (不轰炸宕掉的控制器); 本地枚举失败恒 30s (快重试救不了磁盘问题)
- 可选覆盖: `IMS_SOURCE_HOST` (仅仓库目录在另一台机器时需要; 不配即读本机磁盘) `IMS_SOURCE_USER` `IMS_SOURCE_PASS` `IMS_IDENTITY` `IMS_TARGET_ROOT` (目标机落盘默认根, 默认 `/data/models`; 任务提交时填了 "存放目录" 则被任务级值覆盖) `IMS_MAX_RUNNING` `IMS_LEASE_SECS` `IMS_HEARTBEAT_SECS` `IMS_RETRY_LIMIT` `IMS_POLL_INTERVAL`
- systemd: `deploy/ims-agent.service`, 部署在模型仓库所在的机器; 常驻配置走环境文件 `/etc/ims/ims-agent.env` (样例 `deploy/ims-agent.env.example`, 属主 root:ims, 权限 0640), unit 的 `ExecStartPre` 先跑 `ims-agent --validate-config`, 缺必填项时服务拒绝启动

### SSH 探针 (诊断)

示例中的主机与用户均为模拟数据 (RFC 5737 文档保留网段):

```sh
# 密码路径 (密码从环境变量读, 不进 shell 历史):
IMS_PW='目标机密码' ./ims-agent --probe-ssh 192.0.2.20 root --pass IMS_PW
# 私钥路径 (keyless 场景):
./ims-agent --probe-ssh 192.0.2.20 root --key /path/to/id_ed25519
# 加 --full: 在纯探针之外再走一遍生产临时钥注入+清理 (ims-task-0 标记, 目标机 authorized_keys 零残留):
IMS_PW='目标机密码' ./ims-agent --probe-ssh 192.0.2.20 root --pass IMS_PW --full
```

- 探针走生产的 russh 路径, 分三步打印: [1/3] 连接+认证 (带耗时) / [2/3] 开通道执行 `uname -m` (或 `--cmd` 指定命令) + 退出码 / [3/3] stdout/stderr
- 不加 `--full` 全绿 = 纯 SSH 链路健康, 故障在任务执行链的后续环节 (临时钥注入 / rsync); 加了 `--full` 全绿则注入链也排除, 剩余嫌疑收窄到 rsync / write_file / icheck; 复现失败时错误串自带通道尸检信息 (通道被谁终结 / 是否见过 ExitStatus / 到货字节数 / 命令原文), 原样贴回即可定性
- 生产任务失败日志同样携带通道尸检信息 (自 afdb7d7 版起), 排障时优先看任务日志, 探针用于复现与对照

### 任务落盘目录 (target_root)

- 提交任务时 "存放目录" 填绝对路径 = 该任务的落盘根 (如 `/data/models/custom`); 留空 = 执行它的调度器自己的 `IMS_TARGET_ROOT` 默认值
- 相对路径被 422 拒绝; 该值随 claim 下发给调度器, 不进任何持久配置

### 日志 (RUST_LOG)

- 两个二进制都由 `RUST_LOG` 控制, 默认 `info`: INFO 级覆盖启动配置摘要 / claim 领取 / 目标腿连通 / 临时钥注入 / 传输开始与完成 (含字节数与均速) / 校验结果 / 任务终态 — 成功路径不再静默
- 心跳是 DEBUG 级 (`RUST_LOG=debug` 可见租约续期流, 长传输排障时用)
- 凭据只记 "present(N chars)" 不记值; 私钥只记路径不记内容

## 健康检查

```sh
curl http://<ims>:8080/healthz   # -> ok
```

## 版本与构建

- `cargo build --release` 产出 `target/release/ims` 与 `target/release/ims-agent`
- 内嵌 `icheck` 静态二进制默认不随仓库分发, 按 README「内嵌 iCheck 二进制」章节自行构建放入 `embedded/` 后重新编译
