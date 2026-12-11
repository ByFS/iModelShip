# 部署与升级

常驻部署的分步说明见发行包内 `START.md` (dist 构建时生成); 本文件记录跨版本升级的顺序约束

## 升级顺序 (破坏性变更: claim 不再携带仓库/身份配置)

自本版本起, claim 响应只携带任务与目标机凭据; 模型仓库目录, 目标机落盘根目录与 keyless 私钥全部改为调度器 (ims-agent) 本机环境 (`IMS_MODEL_ROOT` / `IMS_TARGET_ROOT` / `IMS_IDENTITY`), 控制器 (ims) 侧的 `IMS_SOURCE_HOST` / `IMS_SOURCE_USER` / `IMS_SOURCE_PASS` / `IMS_IDENTITY` / `IMS_MODEL_ROOT` 配置项全部移除

升级必须按以下顺序, 不可反序:

1. 先升级每台调度器 (ims-agent) 二进制到本版本, 并确认其环境文件里 `IMS_MODEL_ROOT` (必填) 与 `IMS_TARGET_ROOT` / `IMS_IDENTITY` (可选) 已按本机实际配置; 旧版控制器下发的多余字段新版调度器直接忽略, 升级即兼容
2. 全部调度器升级完成后再升级控制器 (ims) 二进制; 新版控制器的 claim 响应不再携带 `identity` / `source_host` / `source_user` / `source_pass` / `model_root` / `target_root` 字段

反序的后果: 旧版调度器的 `Claimed` 结构缺少这些字段时反序列化失败, 每次领取任务直接报错断连, 直到调度器二进制换新

提示: 调度器与控制器同机部署时 (仓库目录在控制器本机), 同一窗口内先换 `ims-agent` 再换 `ims` 即可
