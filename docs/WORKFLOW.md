# 工程规范与工作流

本文是 iModelShip 的开发约定, 与仓库根 `AGENTS.md` 的全局规范互补: 这里记录**本项目**的术语, 分支, 提交, 发布, 验证与协作纪律

## 1. 术语表

| 术语 | 含义 | 禁止说法 |
|---|---|---|
| 控制器 `ims` | 控制面: 任务队列, 状态机, REST/SSE, SQLite | ims 调度器 |
| 调度器 `ims-agent` | 数据面: claim 领任务, 从本机模型仓库 rsync 直达目标机, 执行 icheck 校验 | 执行代理, agent 节点 |
| 模型仓库 | 调度器本机的权重目录 (`IMS_MODEL_ROOT`) | 源节点 |
| 目标机 | 接收权重的机器 (`ip` + 账号/密码或 keyless) | 目的节点 |
| claim / report | 调度器领取任务 / 上报状态与终态 | 拉取, 轮询 |

仓库目录布局固定为 `来源/作者或仓库/模型名称` 三层 (如 `ModelScope/Qwen/Qwen3.8-27B`), 来源为空时按两层处理

## 2. 分支模型

| 类型 | 从哪切出 | 合回哪里 |
|---|---|---|
| `main` | — | — |
| `develop` | `main` | — |
| `feature/<name>` | `develop` | `develop` |
| `release/<version>` | `develop` | `main` + `develop` |
| `hotfix/<name>` | `main` | `main` + `develop` |

- `<name>` 一律 kebab-case
- **PR 是进入 `develop` 与 `main` 的唯一通道**: 服务端开分支保护 (require PR, enforce admins), 本地 `.git/hooks/pre-push` 拦截直推
- 功能与修复一律走分支 + PR, 包括协调者在内的任何人都不直推 develop/main
- PR 描述必须带自检清单 (4.1), 且经过作者之外的 agent 交叉评审 (4.2) 才能合并
- 合并只用 `gh pr merge --merge`; 合并后删除本地与远端分支, 本地执行 `git pull`
- 同一工作区多 agent 并行时, 编译/测试会互相撞车: 需要并行就让每个 agent 用独立 `git worktree`, 或串行化 (一方到编译绿再放行另一方)

## 3. 提交规范

- 格式: gitmoji + Angular, 标题英文祈使句, 正文列要点
- 原子提交: 一个主题一个 commit, 独立可理解, 独立可回滚
- 不加任何 AI 署名 (Co-Authored-By 等)
- 提交前检查暂存区: 无真实 IP/SN/MAC/密码/token, 无构建产物
- commit 前 `git diff --cached` 确认暂存内容就是本次编辑; commit 后对比 `HEAD` 与工作区, 防工具回滚 (ghost-staged 事故的防御动作)

```
♻️ refactor(outcome): converge dispatch outcomes to success/verified/failed/cancelled
✨ feat(ui): task detail shows live transfer bytes and ETA
🐛 fix(ui): the keyless toggle stays visible when password field hides
```

## 4. Issue 生命周期

1. 反馈或缺陷先开 issue: 现象, 复现步骤, 根因 (已定位时), 验收标准
2. **开发和测试中发现的真实 bug 一律先开 issue 再修**: 不允许"顺手修了再说", issue 是修复决策, 回归记录与版本追踪的唯一凭据
3. 分支提交正文带 `refs #N`; PR 描述带 `Closes #N`
4. CI 双 job 绿 + 交叉评审批准后合并 (`gh pr checks <n> --watch`)
5. **注意**: `Closes #N` 只在合入默认分支 (`main`) 时自动关闭; 我们是先合 `develop`, 所以修复合并后由协调者手动 `gh issue close N --comment "Implemented in #PR, ships in vX.Y.Z"`
6. 设计类 issue: 先贴设计表与备选, 定稿后再实现

### 4.1 PR 自检清单 (PR 描述必带)

作者在 PR 描述末尾贴出并逐项确认:

- [ ] 分支基于最新 `develop`
- [ ] 原子提交, gitmoji + Angular, 无 AI 署名
- [ ] `cargo test` 全绿 (写明 passed / failed 数字)
- [ ] `cargo clippy` 0 warning / 0 error
- [ ] 行为改动有测试; UI 改动有隔离实例的真实点击记录
- [ ] 文档按需同步 (API / DESIGN / cli / WORKFLOW)
- [ ] 无真实 IP/SN/MAC/密码/token, 无构建产物
- [ ] 无未完成 TODO / 占位 / 静默降级
- [ ] 关联 issue (`Closes #N` 或 `refs #N`)
- [ ] N/A 规则: 纯文档改动可把 test / clippy 标为 N/A 并注明 CI 门禁在 PR 上运行; 非 bug 的政策类 PR 可不关联 issue, 但必须写明决策来源
- [ ] 变更点列表 (一句话一个, 供评审对照)

### 4.2 交叉评审 (agent 之间)

- 作者 agent 之外的另一个 agent 担任评审: 读完整 diff, 复跑门禁或针对性测试, 在 PR 上留下评审评论
- 评审结论必须是一条 PR 评论, 首行写明结论并带评审者标识, 两种取值:
  - `REVIEW: APPROVED` 批准, 可合并
  - `REVIEW: CHANGES REQUESTED` 要求修改, 列出阻断项与建议项
- 不要依赖 GitHub 的 approve / request-changes 状态: 所有 agent 共用同一个 GitHub 账号, GitHub 会拒绝 "Can not approve/request changes on your own pull request"; 评审以评论为准, 协调者合并前确认 PR 里存在最新的 `REVIEW: APPROVED`
- 阻断项修完并复跑通过后, 由评审者重新贴 `REVIEW: APPROVED`; 建议项记录在 PR 里, 需要时转 issue
- 协调者合并前确认: CI 绿 + 最新评审评论为 APPROVED
- 纯文档改动同样走交叉评审, 评审可只读 diff 不跑构建
- 分支保护现状: required_approving_review_count = 0, 必过检查为 test 与 musl-release; 评审批准是社会约定, 由协调者在合并前人工把关

## 5. CI 门禁

`.github/workflows/ci.yml` 两个必过 job:

- `test`: `cargo test`
- `musl-release`: `cargo clippy -- -D warnings` + `x86_64-unknown-linux-musl` 发布构建

本地等价门禁 (提交前):

```sh
export HOME=/home/fs
cargo test 2>&1 | awk '/test result: ok/ {p+=$4} /test result: FAILED/ {f+=$5; print} END {print p " passed, " f+0 " failed"}'
cargo clippy --quiet 2>&1 | grep -cE '^warning|^error'
```

基线: 全绿且 clippy 0 才允许提交与合并

## 6. 版本与发布

- 开发阶段 `v0.x.y`, 正式版本 `vX.Y.Z`; 预发布加后缀 (`-alpha.N` / `-beta.N` / `-rc.N`)
- 每批功能合并后升 minor, 纯修复升 patch, 在发布前统一 `Cargo.toml` bump
- bump 提交正文列出该版本涵盖的功能与破坏性变更
- 发布流程: `release/<version>` 分支 -> PR 合 `main` -> `git tag -a vX.Y.Z` -> 回合并 PR 进 `develop` -> 删除 release 分支
- 用户验收通过的批次才发 tag; 未验收的批次只出 dist 二进制

## 7. 构建与分发

- 静态 musl 构建 (目标机 Ubuntu 22.04 无 glibc 2.38):

```sh
cargo build --release --target x86_64-unknown-linux-musl
rm -f dist/ims dist/ims-agent
cp target/x86_64-unknown-linux-musl/release/{ims,ims-agent} dist/
sha256sum dist/ims dist/ims-agent | tee dist/SHA256SUMS
```

- `dist/` 与 `target/` 不入库; 交付时报告两个文件哈希前 8 位
- 控制器与调度器改动面不同: 每次按改动报告该换哪个二进制, 双方都改时提示两个都换
- 发布前必须冒烟: 启动 `dist/ims` (临时 DB + 高位端口) 确认首页 200

## 8. 验证标准

- 行为改动: 跑覆盖该行为的测试; 改了函数返回值或输出, 同时跑调用方测试并更新断言
- UI 改动: 隔离实例 (高位端口 + 临时 DB) + 真实点击走完整链路; API 级 e2e 不算 UI 验收
- 边界条件: 请求点名的每个输入, 顺序, 错误路径都要实际执行, 不靠推理
- 未运行的检查不声称通过; 失败原因未定位前不修

## 9. 安全红线

- 仓库不出现真实 IP, SN, MAC, 主机名, 密码, token; 示例统一用模拟数据 (`192.0.2.x`, `SN0000000001`, `AA:BB:CC:DD:EE:01`, `PASSWORD`)
- 凭据明文只在创建响应出现一次, 库里只存 SHA-256; 吊销立即 401
- 生产只读: 生产机测试只推送到本地哑服务, 不碰生产数据
- 含凭据的 env/inventory 文件不入库 (见 `.gitignore`)

## 10. 多 agent 协作

- 角色: 协调者 (分支, 合并, PR, dist, 用户沟通) + 前端 (`static/`, `tests/frontend.rs`, UI 文案) + 后端 (`src/`, 非前端测试, API/DESIGN 文档)
- 沟通走 IRC (`write agent://<id>`), 交付内容: 分支名, commit hash, 验证数字, PR 自检清单
- 共享工作区时同一时刻只允许一个 agent 跑编译类命令; 需要真正并行时各用独立 worktree
- **交叉评审**: 前端提的 PR 由后端评审, 后端提的 PR 由前端评审; 作者不得评审自己的 PR; 评审意见 (批准或阻断项) 贴在 PR 上
- 协调者收尾: 全量门禁 -> 各自原子提交 -> 依次 PR -> 交叉评审 -> CI -> 合并 -> 统一出 dist

## 11. 文档职责

| 文件 | 内容 |
|---|---|
| `README.md` | 定位, 功能, 架构, 快速开始, 部署 |
| `docs/DESIGN.md` | 状态机, 数据模型, 关键设计决策 |
| `docs/API.md` | REST/SSE/agent 数据面契约与报文 |
| `docs/cli.md` | 两个二进制的命令行用法与诊断 |
| `docs/WORKFLOW.md` | 本文: 工程规范与工作流 |

`docs/NOTES.md` (踩坑与结论) 属于本地工作记录, 按 `.gitignore` 不入库