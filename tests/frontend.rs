//! Frontend + models surface tests. The catalog is agent-reported: tests
//! seed it through the token-gated catalog endpoint.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use ims::app;
use ims::config::Config;
use ims::queue::runner::Runner;
use ims::state::AppState;
use ims::store::db::Sqlite;

/// A signed admin session cookie for tests that are not about auth.
fn session_cookie(st: &AppState) -> String {
    use axum::response::IntoResponse;
    use axum_extra::extract::cookie::{Cookie, PrivateCookieJar};
    let payload = serde_json::json!({"id": 1, "name": "test-admin", "role": "admin"}).to_string();
    let jar = PrivateCookieJar::new(st.cookie_key.clone()).add(Cookie::new("session", payload));
    let resp = jar.into_response();
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|c| c.split(';').next())
        .map(|c| c.to_string())
        .expect("session cookie")
}

/// Router with a mock ConnectInfo layer (oneshot has no socket) and an
/// injected admin session so model/management tests stay focused.
fn test_app(st: AppState) -> axum::Router {
    use axum::extract::Request;
    use axum::middleware::Next;
    let addr: std::net::SocketAddr = "127.0.0.1:9000".parse().unwrap();
    let cookie = session_cookie(&st);
    app::router(st)
        .layer(axum::middleware::from_fn(
            move |mut req: Request, next: Next| async move {
                req.extensions_mut()
                    .insert(axum::extract::ConnectInfo(addr));
                next.run(req).await
            },
        ))
        .layer(axum::middleware::from_fn(
            move |mut req: Request, next: Next| {
                let cookie = cookie.clone();
                async move {
                    req.headers_mut().insert(
                        "cookie",
                        axum::http::HeaderValue::from_str(&cookie).unwrap(),
                    );
                    next.run(req).await
                }
            },
        ))
}

fn test_state() -> AppState {
    let db = Arc::new(Mutex::new(Sqlite::open(":memory:").unwrap()));
    let runner = Runner::new(db.clone(), Config::default());
    let cfg = Config {
        agent_token: Some("t0".into()),
        ..Config::default()
    };
    AppState::new(db, runner, cfg)
}

async fn report_catalog(app: &axum::Router) {
    let cat = serde_json::json!({
        "models": [
            {"author": "Qwen", "name": "Qwen3-VL-2B-Instruct",
             "size_bytes": 4000000000u64, "files": 12, "anchored": true},
            {"author": "OpenBMB", "name": "MiniCPM5-1B",
             "size_bytes": 1000000000u64, "files": 8, "anchored": false},
        ],
        "source_ok": true
    });
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/agent/catalog")
                .header("authorization", "Bearer t0")
                .header("content-type", "application/json")
                .body(Body::from(cat.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn root_serves_index_with_title() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("<title>权重分发台</title>"), "title missing");
    assert!(
        html.contains("id=\"agentSel\""),
        "agent selector present on submit form"
    );
    assert!(
        !html.contains("id=\"agentList\""),
        "transport card folded into the unified table"
    );
    assert!(
        html.contains("id=\"tokenList\""),
        "unified node table present in node admin"
    );
    assert!(
        html.contains("id=\"genTokenBtn\""),
        "credential generate button present"
    );
    assert!(
        html.contains("function copyText("),
        "one-click copy helper present"
    );
    assert!(
        html.contains("showModelDetail"),
        "model row click opens detail preview"
    );
    assert!(
        html.contains("id=\"toStep2\""),
        "wizard step1 next button present"
    );
    assert!(
        html.contains("id=\"toStep3\""),
        "wizard step2 next button present"
    );
    // 表单校验接线: ip/user/pass oninput + keyless onchange 都要触发 validate
    let validate_bindings = html.matches("validate").count();
    assert!(
        validate_bindings >= 8,
        "target form revalidates on every input"
    );
    assert!(
        html.contains("fail_phase"),
        "failure badges render by the phase the task died in"
    );
    assert!(
        html.contains("last_error"),
        "failure reason rides the badge title"
    );
    assert!(
        html.contains("title=\"'+esc(t.last_error)"),
        "failed badges carry the reason as a hover title"
    );
    assert!(
        !html.contains("err-summ"),
        "the visible error summary is gone from the board"
    );
    assert!(
        html.contains("data-sort=\"dur\""),
        "board duration column is sortable"
    );
    assert!(
        html.contains("data-sort=\"size\""),
        "board size column is sortable"
    );
    assert!(
        html.contains("data-sort=\"time\""),
        "board time column is sortable"
    );
    assert!(
        html.contains("setTaskSort"),
        "board sorting state machine present"
    );
    // 登录后必须启动 SSE: 会话恢复与登录成功共用 afterAuth, 防"重新登录后不刷新"回归
    assert!(
        html.contains("function afterAuth"),
        "single post-auth bootstrap path"
    );
    assert!(
        html.contains("afterAuth(u)"),
        "login goes through the bootstrap"
    );
    assert!(
        html.contains("if(es && es.readyState !== EventSource.CLOSED)"),
        "SSE connect is idempotent"
    );
    assert!(
        html.contains("closeSSE()"),
        "logout closes the event stream"
    );
    // issue #48: 状态格 dot+徽章同容器, 窄列不拆行
    assert!(
        html.contains("class=\"status-cell\""),
        "status cell keeps dot and badge together"
    );
    assert!(
        html.contains("function fmtClock"),
        "board clock formatter present"
    );
    // issue #49: 终态删除 + 批量清理入口, 且动作函数挂到全局 (内联 onclick 需要)
    assert!(
        html.contains("function deleteTask"),
        "detail offers task deletion"
    );
    assert!(
        html.contains("function pruneDone"),
        "dashboard offers bulk prune"
    );
    assert!(html.contains("/api/tasks/prune"), "prune endpoint wired");
    assert!(
        html.contains("window.deleteTask"),
        "delete handler reaches inline onclick scope"
    );
    assert!(
        html.contains("window.pruneDone"),
        "prune handler reaches inline onclick scope"
    );
    // issue #50: cancel/返回 按钮曾被内联 onclick 引用但未暴露
    assert!(
        html.contains("window.cancelTask"),
        "cancel handler reaches inline onclick scope"
    );
    assert!(
        html.contains("window.goTo"),
        "goTo reaches inline onclick scope"
    );
    assert!(
        html.contains("function logLineHTML"),
        "log lines render level and clock"
    );
    assert!(html.contains("log-warn"), "warn log level styling present");
    assert!(html.contains("log-err"), "error log level styling present");
    assert!(
        html.contains("code-block"),
        "startup command renders in a code block"
    );
    assert!(
        html.contains("function fmtRel"),
        "relative time helper present"
    );
    assert!(html.contains("setTreeSort"), "tree column sorting present");
    assert!(
        html.contains("heatSummary"),
        "dispatch heat summary on the detail card"
    );
    assert!(
        html.contains("从未调度"),
        "never-dispatched models marked in the tree"
    );
    assert!(
        html.contains("plat-tag"),
        "model origin tag present in tree and step2 lists"
    );
    assert!(
        html.contains("modelKey"),
        "three-part model key with platform in the signature"
    );
    assert!(
        html.contains("?platform="),
        "history request separates dual-source models by platform"
    );
    assert!(
        html.contains("preview-author\">'+esc(m.author)+'/'+esc(m.name)"),
        "preview shows the full author/name"
    );
    // Stored-XSS regression: model identity travels in data-* attributes,
    // never inside an inline event-handler JS string that HTML decoding
    // could break out of.
    assert!(
        html.contains("data-platform=\""),
        "model row carries a data platform"
    );
    assert!(
        html.contains("data-author=\""),
        "model row carries a data author"
    );
    assert!(
        html.contains("data-name=\""),
        "model row carries a data name"
    );
    assert!(
        html.contains("data-sort=\""),
        "tree headers carry a data sort key"
    );
    assert!(
        html.contains("badge ok\">成功"),
        "non-fail terminal tasks badge as 成功"
    );
    assert!(
        !html.contains("badge warn\">未校验"),
        "the confusing 未校验 badge is gone"
    );
    assert!(
        html.contains("t.result !== 'cancelled' && t.result !== 'failed'"),
        "success rate counts success/verified and excludes cancelled/failed"
    );
    assert!(
        html.contains("r==='failed' ? 'err' : (r==='cancelled' ? 'warn' : 'ok')"),
        "done rows paint green unless failed or cancelled"
    );
    assert!(html.contains("fmtSpeed"), "speed formatter present");
    assert!(
        html.contains("等待数据"),
        "running tasks without speed show a waiting state"
    );
    assert!(html.contains("已传输"), "detail shows transferred bytes");
    assert!(
        html.contains("剩余约"),
        "detail shows remaining time estimate"
    );
    assert!(
        html.contains("total_bytes"),
        "total bytes drive the transfer summary"
    );
    assert!(html.contains("已运行"), "running tasks show elapsed time");
    assert!(
        html.contains("总耗时"),
        "finished tasks show total duration"
    );
    assert!(
        !html.contains("onclick=\"showModelDetail"),
        "no inline model click handler"
    );
    assert!(
        !html.contains("onchange=\"toggleModel"),
        "no inline model change handler"
    );
    assert!(
        !html.contains("onchange=\"toggleVerify"),
        "no inline verify handler"
    );
    assert!(
        !html.contains("onclick=\"setAuthor"),
        "no inline author chip handler"
    );
    assert!(
        !html.contains("onclick=\"setTreeSort"),
        "no inline sort handler"
    );
    // 免密开关独立行: 开免密只隐藏密码输入 field, 开关自身永远可见 (issue #30)
    assert!(html.contains("id=\"keyless\""), "keyless toggle present");
    assert!(
        html.find("id=\"keyless\"").unwrap() < html.find("id=\"field-pass\"").unwrap(),
        "keyless toggle sits outside the password field so hiding it cannot take the toggle"
    );
}

#[tokio::test]
async fn index_ships_design_system_and_shell() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);

    // 调色板 + 语义令牌: 十六进制只出现在 :root 调色板层
    assert!(html.contains("--brand-500:#6366F1"), "indigo brand ramp");
    assert!(html.contains("--neutral-900:#0D1218"), "neutral ramp");
    assert!(
        html.contains("html[data-theme=\"light\"]") && html.contains("html[data-theme=\"dark\"]"),
        "both theme token blocks exist"
    );
    assert!(
        html.contains("--text-primary:var(--neutral-800)")
            && html.contains("--brand:var(--brand-600)"),
        "semantic tokens map to palette"
    );
    assert!(
        html.contains("--chart-running:") && html.contains("--chart-verified:"),
        "chart tokens defined"
    );
    let style_start = html.find("<style>").expect("style block");
    let style_end = html.find("</style>").expect("style close");
    let css = &html[style_start..style_end];
    let root_start = css.find(":root{").expect("palette root");
    let root_end = root_start + css[root_start..].find("}\n").expect("palette end");
    let outside_palette = format!("{}{}", &css[..root_start], &css[root_end..]);
    let mut hex_outside = Vec::new();
    for (i, line) in outside_palette.lines().enumerate() {
        if has_hex_color(line) {
            hex_outside.push(i);
        }
    }
    assert!(
        hex_outside.is_empty(),
        "hex colors only live in the :root palette: {hex_outside:?}"
    );
    assert!(!html.contains("#0d7f8a"), "legacy teal palette removed");

    // 字号/圆角/动效令牌与 reduced-motion
    assert!(html.contains("--fs-h1:36px"), "display scale token");
    assert!(html.contains("--radius-md:8px"), "radius token");
    assert!(
        html.contains("--dur-1:120ms") && html.contains("--ease-out:cubic-bezier(0,0,.2,1)"),
        "motion tokens defined"
    );
    assert!(
        html.contains("@media (prefers-reduced-motion: reduce)"),
        "reduced motion honoured"
    );
    assert!(
        !html.contains("font-weight:600") && !html.contains("font-weight:300"),
        "type weights limited to 400/500/700/800"
    );

    // 组件状态: 按钮/输入/开关/浮层/弹窗/提示
    assert!(
        html.contains(".btn-primary:hover") && html.contains(".btn:disabled"),
        "button states styled"
    );
    assert!(html.contains(".btn-ghost"), "ghost button primitive");
    assert!(
        html.contains("input[type=text]:focus") && html.contains("input.invalid"),
        "field focus and error states"
    );
    assert!(
        html.contains(".sw input:checked + .sw-track"),
        "switch primitive"
    );
    assert!(html.contains(":focus-visible"), "keyboard focus ring");
    assert!(
        html.contains("box-shadow:var(--shadow-modal)"),
        "modal elevation token"
    );
    assert!(
        html.contains(".toast.show") && html.contains(".dropdown:not(.hidden)"),
        "toast and overlay open states"
    );
    assert!(
        html.contains(".drawer-mask") && html.contains(".modal-mask:not(.hidden)"),
        "drawer and modal visibility transitions"
    );
    assert!(
        html.matches("var(--ease-in)").count() >= 6,
        "exit transitions use the ease-in curve"
    );

    // 应用外壳: 分组侧栏 + 收起 + 滑块 + 顶栏面包屑/搜索/消息/头像
    assert!(
        html.contains("id=\"sidebarToggle\""),
        "sidebar collapse toggle"
    );
    assert!(html.contains("id=\"navPill\""), "sliding nav pill");
    assert!(html.contains("id=\"adminNavGroup\""), "admin nav group");
    assert!(
        html.contains("工作台") && html.contains("管理"),
        "nav groups present"
    );
    assert!(
        html.contains("data-view=\"dashboard\"") && html.contains(">概览<"),
        "dashboard renamed to 概览"
    );
    assert!(
        !html.contains("仪表盘") && !html.contains("源节点"),
        "legacy 仪表盘/源节点 terms removed"
    );
    assert!(html.contains("模型仓库"), "repo status label");
    assert!(
        html.contains("id=\"breadcrumbs\"") && html.contains("aria-label=\"面包屑\""),
        "breadcrumb landmark"
    );
    assert!(
        html.contains("id=\"globalSearch\"")
            && html.contains("placeholder=\"搜索任务、模型…\"")
            && html.contains("id=\"searchDrop\""),
        "topbar global search"
    );
    assert!(
        html.contains("id=\"notifBtn\"")
            && html.contains("id=\"notifCount\"")
            && html.contains("id=\"notifDrop\""),
        "notification bell with real-signal dropdown"
    );
    assert!(
        html.contains("id=\"menuToggle\"")
            && html.contains("id=\"drawerMask\"")
            && html.contains("side-open"),
        "mobile drawer wiring"
    );
    assert!(
        html.contains("class=\"skip-link\"") && html.contains("id=\"mainContent\""),
        "skip link targets main content"
    );

    // 交互逻辑: 主题/侧栏持久化, 面包屑, 搜索, 消息, 焦点陷阱
    assert!(
        html.contains("localStorage.getItem('ims.theme')")
            && html.contains("localStorage.setItem('ims.theme'"),
        "theme choice persisted"
    );
    assert!(
        html.contains("localStorage.getItem('ims.sidebar')")
            && html.contains("localStorage.setItem('ims.sidebar'"),
        "sidebar state persisted"
    );
    assert!(
        html.contains("function renderBreadcrumbs")
            && html.contains("function renderSearch")
            && html.contains("function renderNotifications")
            && html.contains("function pickSearchResult")
            && html.contains("function trapFocus"),
        "shell behaviours implemented"
    );
    assert!(
        html.contains("setAttribute('aria-current', 'page')"),
        "active nav item marks aria-current"
    );

    // 登录页: 品牌区 + 360px 登录卡 + 主题切换
    assert!(html.contains("class=\"login-panel\""), "login split panel");
    assert!(html.contains("class=\"login-hero\""), "login brand area");
    assert!(html.contains("id=\"loginThemeBtn\""), "login theme toggle");
    for id in ["login-user", "login-pass", "login-btn", "loginError"] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "login control {id} kept"
        );
    }
    assert!(html.contains("默认管理员"), "default password hint kept");
}

#[tokio::test]
async fn index_ships_overview_dashboard() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);

    // 概览页骨架: hero + 三图 + 任务区, 关键统计并入趋势卡头部摘要
    for id in [
        "heroCard",
        "trendSummary",
        "overviewCharts",
        "workloadCard",
        "trendCard",
        "outcomeCard",
        "workloadChart",
        "trendChart",
        "outcomeChart",
        "workloadTable",
        "trendTable",
        "outcomeTable",
        "workloadExpand",
        "trendExpand",
        "outcomeExpand",
        "filters",
        "taskList",
        "pruneDoneBtn",
        "chartTip",
        "sseBanner",
        "sseRetryBtn",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "overview element {id} present"
        );
    }
    assert!(
        html.contains("data-task-view=\"board\"") && html.contains("data-task-view=\"table\""),
        "board/table segmented toggle present"
    );
    assert!(
        html.contains("data-wl-metric=\"count\"") && html.contains("data-wl-metric=\"bytes\""),
        "workload count/bytes toggle present"
    );
    for chart in ["trend", "outcome", "workload"] {
        assert!(
            html.contains(&format!("data-table-toggle=\"{chart}\"")),
            "data table toggle for {chart}"
        );
    }
    assert!(
        !html.contains("id=\"taskSearch\""),
        "task search removed from overview toolbar (global search is the only search)"
    );
    assert!(
        !html.contains("draggable") && !html.contains("ondragstart"),
        "board intentionally has no drag interactions"
    );

    // 当前分发 hero / 封面 / 统计口径 / 看板 / 图表逻辑均在页面内
    for func in [
        "function renderOverview(",
        "function renderHero(",
        "function renderTrendSummary(",
        "function renderOverviewCharts(",
        "function trendSVG(",
        "function donutSVG(",
        "function workloadHTML(",
        "function renderBoard(",
        "function renderTaskTable(",
        "function setTaskViewMode(",
        "function computeChangedIds(",
        "function setSseBanner(",
        "function showChartTip(",
        "function bindOverviewEvents(",
    ] {
        assert!(html.contains(func), "overview function {func} present");
    }
    assert!(
        html.contains("agent_id") && html.contains("未分配"),
        "hero and board use claimed dispatcher id with unassigned fallback"
    );
    assert!(
        html.contains("data-chart=\"trend\"")
            && html.contains("data-chart=\"outcome\"")
            && html.contains("data-chart=\"workload\""),
        "chart elements carry data-chart keys"
    );
    assert!(
        html.contains("localStorage.setItem('ims.taskView'")
            && html.contains("localStorage.getItem('ims.taskView')"),
        "task view choice persisted"
    );
    assert!(
        html.contains("成功 + 校验通过") && html.contains("取消不计入"),
        "7-day success rate definition documented and implemented"
    );
    assert!(
        !html.contains("id=\"statGrid\"")
            && !html.contains("class=\"stat-grid\"")
            && !html.contains("function renderStats(")
            && !html.contains(".stat-grid{")
            && !html.contains(".stat .num{"),
        "four overview stat tiles removed (moved into trend header summary)"
    );
    assert!(
        html.contains("function renderTrendSummary(")
            && html.contains("今日完成 ' + doneToday + ' · 近 7 天成功率 ")
            && html.contains("(成功 ' + succ + ' / 失败 ' + failed + ')")
            && html.contains("renderTrendSummary();"),
        "trend header summary renders today completed and 7-day success rate"
    );
    assert!(
        html.contains("tasks = snapshot"),
        "optimistic cancel/delete has rollback snapshot"
    );
    assert!(
        html.contains("kcard-changed") && html.contains("var(--chart-verified)"),
        "changed-card highlight and chart tokens wired"
    );
    assert!(
        html.contains("data-go=\"dispatch\""),
        "empty overview offers the dispatch CTA"
    );
    assert!(
        html.contains("sseRetryBtn") && html.contains("正在重新连接实时更新"),
        "SSE disconnect banner offers retry"
    );
}

#[tokio::test]
async fn index_ships_task_detail_timeline() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);

    // 详情页结构: 标题/元信息/进度/时间轴/日志控制/模型/结果
    for id in [
        "detailTitle",
        "detailMeta",
        "detailActions",
        "detailProgress",
        "detailTimeline",
        "detailTimelineNote",
        "detailLog",
        "detailLogCount",
        "detailLogLevels",
        "detailPhaseChip",
        "detailLogFollow",
        "detailLogCopy",
        "detailModels",
        "detailModelsNote",
        "detailResult",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "detail element {id} present"
        );
    }
    for level in ["ALL", "INFO", "WARN", "ERROR"] {
        assert!(
            html.contains(&format!("data-log-level=\"{level}\"")),
            "log level filter {level} present"
        );
    }
    for text in [
        "全部",
        "跟随最新",
        "复制",
        "排队",
        "连接",
        "传输",
        "校验",
        "清理",
    ] {
        assert!(
            html.contains(text),
            "detail timeline/log copy {text} present"
        );
    }
    assert!(
        html.contains("该任务无阶段级日志"),
        "legacy task fallback note present"
    );
    assert!(
        html.contains("任务尚未开始, 显示等待/执行两段"),
        "queued task fallback uses not-started copy"
    );
    assert!(
        html.contains("进行中 ' + clampPct01(t.progress) + '% · ' + fmtDur(p.dur)"),
        "active phase sub-line shows explicit progress and duration"
    );
    assert!(
        html.contains("等待") && html.contains("执行"),
        "legacy two-phase fallback labels present"
    );
    // 阶段时间轴: 宽度按真实耗时 (flex-grow), 填充按完成比例 (height), 状态类齐全
    for cls in [
        "phase-strip",
        "phase-track",
        "phase-seg",
        "phase-fill",
        "phase-label",
        "phase-sub",
        "completed",
        "active",
        "failed",
        "cancelled",
        "skipped",
        "pending",
        "selected",
    ] {
        assert!(html.contains(cls), "phase timeline class {cls} present");
    }
    for func in [
        "function buildDetailTimeline(",
        "function phaseMarkers(",
        "function phaseRuleFromMsg(",
        "function phaseSegmentHTML(",
        "function renderDetailTimeline(",
        "function renderDetailLogs(",
        "function detailLogPhaseFor(",
        "function syncTimelineSelection(",
        "function renderDetailProgress(",
        "function renderDetailResult(",
        "function detailLastError(",
        "function bindDetailEvents(",
        "function parseLogs(",
        "function fmtHms(",
    ] {
        assert!(html.contains(func), "detail function {func} present");
    }
    assert!(
        html.contains("flex-grow:' + grow"),
        "phase width proportional to real duration"
    );
    assert!(
        html.contains("height:' + p.fill + '%"),
        "phase fill height uses completion ratio"
    );
    assert!(
        html.contains("data-tip=\"' + esc(tip)"),
        "phase hover/focus tooltip wired"
    );
    assert!(
        html.contains("aria-pressed"),
        "phase/level filters expose pressed state"
    );
    // 进度读数: 真实速度/传输量/剩余约/已运行/总耗时; 不伪造进度
    for key in [
        "状态",
        "速度",
        "已传输",
        "剩余约",
        "已运行",
        "总耗时",
        "完成时间",
    ] {
        assert!(html.contains(key), "progress reading {key} present");
    }
    assert!(
        html.contains("等待数据") && html.contains("fmtSpeed(t.speed)"),
        "missing speed reads 等待数据 instead of 0"
    );
    assert!(
        html.contains("total_bytes != null"),
        "transferred/eta hidden when total_bytes is unknown"
    );
    assert!(
        html.contains("d-track-fill") && html.contains("d-tick") && html.contains("d-readings"),
        "progress track with quarter ticks and readings present"
    );
    assert!(
        html.contains("排队中") && html.contains("等待调度") && html.contains("已取消"),
        "non-running states show state text rather than fake percentages"
    );
    // 日志: 等级过滤计数/阶段过滤/跟随/复制
    assert!(
        html.contains("显示 ' + filtered.length + ' / ' + parsed.length + ' 行"),
        "filtered log line count rendered"
    );
    assert!(
        html.contains("detailLogLevel")
            && html.contains("detailLogPhase")
            && html.contains("detailFollow"),
        "log filter/follow state present"
    );
    assert!(
        html.contains("当前筛选条件下暂无日志") && html.contains("暂无日志"),
        "log empty states present"
    );
    assert!(
        html.contains("id=\"detailLog\" role=\"log\" aria-live=\"off\""),
        "log stream does not auto-announce updates"
    );
    assert!(
        html.contains("scrollTop")
            && html.contains("scrollHeight")
            && html.contains("clientHeight"),
        "log auto-follow bottom logic present"
    );
    assert!(
        html.contains("data-phase=\"' + esc(phase) + '\""),
        "log lines carry phase for phase filtering"
    );
    assert!(
        html.contains("copyText(text, '已复制 ' + detailVisibleLogs.length + ' 行日志')"),
        "filtered logs copy action wired"
    );
    // 结果面板: 失败阶段 + 最后错误全文 + 完成时间
    assert!(
        html.contains("失败阶段") && html.contains("最后错误"),
        "failure result shows phase and full last error"
    );
    assert!(
        html.contains("remove_key") && html.contains("fail_phase"),
        "cleanup failure phase mapped alongside documented fail phases"
    );
    assert!(
        html.contains("d-error-detail") && html.contains("detailLastError(t)"),
        "last error derived from detail logs when API omits it"
    );
    // 模型明细: 无装饰封面, 保留平台来源与真实大小 (目录命中时)
    assert!(
        html.contains("d-model-row")
            && !html.contains("cover-sm")
            && html.contains("meta.push(m.platform || '默认仓库');"),
        "detail model rows drop decorative covers and keep platform meta"
    );
    assert!(
        html.contains("fmtBytes(m.size_bytes || 0)") && html.contains("大小 —"),
        "model size from real catalog, unknown marked honestly"
    );
    assert!(
        !html.contains("class=\"pbar\"") && !html.contains("class=\"dm-bar\""),
        "legacy fake progress bars removed from detail"
    );
}

#[tokio::test]
async fn index_scopes_tooltip_delegation_away_from_sidebar() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);

    // 收起态侧栏导航依赖 data-tip 伪元素提示, 不能命中图表/时间轴 tooltip 委托
    for tip in ["概览", "权重分发", "节点管理", "用户管理"] {
        assert!(
            html.contains(&format!("data-tip=\"{tip}\"")),
            "collapsed nav item {tip} keeps its data-tip"
        );
    }
    assert!(
        html.contains("var tipSel = '#overviewCharts [data-tip], #detailTimeline [data-tip]'"),
        "global tooltip delegation is scoped to overview charts and detail timeline"
    );
    assert_eq!(
        html.matches("closest(tipSel)").count(),
        4,
        "all four tooltip event delegates use the scoped selector"
    );
    assert!(
        !html.contains("closest('[data-tip]')"),
        "no unscoped data-tip delegation remains (sidebar nav must not open chart tooltip)"
    );
    assert!(
        html.contains("', 开始 ' + fmtHms(p.start) + ', 耗时 ' + fmtDur(p.dur)"),
        "phase aria-label uses ASCII comma separators"
    );
    assert!(
        !html.contains("，"),
        "static page contains no full-width Chinese comma"
    );
}

fn raw_px_font_sizes(css: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in css.lines() {
        let mut bad = false;
        for (idx, _) in line.match_indices("font-size:") {
            let rest = &line[idx + "font-size:".len()..];
            let value = rest.split([';', '}']).next().unwrap_or("").trim();
            if value.ends_with("px") {
                bad = true;
            }
        }
        if bad {
            out.push(line.trim().to_string());
        }
    }
    out
}

fn split_css_values(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut depth = 0i32;
    for (i, ch) in value.char_indices() {
        match ch {
            '(' => {
                depth += 1;
                if start.is_none() {
                    start = Some(i);
                }
            }
            ')' => {
                depth -= 1;
            }
            c if c.is_whitespace() && depth == 0 => {
                if let Some(st) = start.take() {
                    out.push(&value[st..i]);
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(i);
                }
            }
        }
    }
    if let Some(st) = start {
        out.push(&value[st..]);
    }
    out
}

fn off_scale_spacing_lines(css: &str) -> Vec<String> {
    let props = [
        "margin",
        "margin-top",
        "margin-right",
        "margin-bottom",
        "margin-left",
        "padding",
        "padding-top",
        "padding-right",
        "padding-bottom",
        "padding-left",
        "gap",
        "row-gap",
        "column-gap",
    ];
    let scale = [0.0, 4.0, 8.0, 12.0, 16.0, 24.0, 32.0, 48.0, 64.0];
    let mut bad = Vec::new();
    for line in css.lines() {
        let mut buf = String::new();
        for ch in line.chars() {
            match ch {
                '{' => buf.clear(),
                ';' | '}' => {
                    let decl = buf.trim().to_string();
                    buf.clear();
                    let Some((prop, value)) = decl.split_once(':') else {
                        continue;
                    };
                    let prop = prop.trim();
                    if !props.contains(&prop) {
                        continue;
                    }
                    let mut line_bad = false;
                    for tok in split_css_values(value.trim()) {
                        if tok.contains("var(")
                            || tok.contains("calc(")
                            || tok.contains('%')
                            || tok.contains("auto")
                            || tok.contains("em")
                            || tok.contains("inherit")
                        {
                            continue;
                        }
                        if let Some(num) = tok.strip_suffix("px") {
                            if let Ok(v) = num.parse::<f64>() {
                                if !scale.contains(&v.abs()) && v.abs() > 2.0 {
                                    line_bad = true;
                                    break;
                                }
                            }
                        }
                    }
                    if line_bad {
                        bad.push(line.trim().to_string());
                    }
                }
                _ => buf.push(ch),
            }
        }
    }
    bad
}

#[tokio::test]
async fn index_ships_redesigned_pages_and_cleanup() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);

    let style_start = html.find("<style>").expect("style block");
    let style_end = html.find("</style>").expect("style close");
    let css = &html[style_start..style_end];

    // 静态清理: 字号只走阶梯令牌, 间距按八级 (sr-only -1px 与 segmented 2px 视觉校正除外)
    let raw_fonts = raw_px_font_sizes(css);
    assert!(
        raw_fonts.is_empty(),
        "font-size must use scale tokens, raw px found: {raw_fonts:?}"
    );
    let bad_spacing = off_scale_spacing_lines(css);
    assert!(
        bad_spacing.is_empty(),
        "spacing must use 4/8/12/16/24/32/48/64, off-scale lines: {bad_spacing:?}"
    );
    for alias in [
        "--fg",
        "--fg-muted",
        "--surface-2",
        "--accent",
        "--accent-soft",
        "--accent-ink",
        "--ok",
        "--ok-soft",
        "--warn",
        "--warn-soft",
        "--err",
        "--err-soft",
        "--run",
        "--run-soft",
        "--mono",
        "--sans",
    ] {
        assert!(
            !html.contains(&format!("var({alias})")),
            "legacy alias {alias} must not be used"
        );
        assert!(
            !html.contains(&format!("{alias}:")),
            "legacy alias {alias} definition must be removed"
        );
    }
    assert!(
        !html.contains("var(--radius)"),
        "legacy --radius alias must not remain"
    );
    assert!(
        !html.contains("旧页面兼容别名"),
        "legacy alias comment removed"
    );
    assert!(
        !html.contains("font-weight:600")
            && !html.contains("font-weight: 600")
            && !html.contains("fontWeight = '600'")
            && !html.contains("fontWeight='600'")
            && !html.contains("style.fontWeight"),
        "font weight 600 must not appear in CSS or JS"
    );
    for dead in [
        ".mini-badge",
        ".user-row",
        ".admin-grid",
        ".d-sec",
        ".m-sub",
    ] {
        assert!(!html.contains(dead), "legacy style {dead} removed");
    }
    assert!(
        !html.contains("style=\"color:#") && !html.contains("style=\"background:#"),
        "no inline component hex colors"
    );

    // 登录页: 新 primitives + 错误提示 aria + loading 态
    assert!(
        html.contains("id=\"loginError\" role=\"alert\"")
            && html.contains("aria-describedby=\"loginError\""),
        "login error associated with inputs and announced"
    );
    assert!(
        html.contains("loginSubmitting") && html.contains("登录中…"),
        "login submit has guarded loading state"
    );

    // 分发向导: 既有 id/流程保留, 新布局/封面/校验/loading 全部接线
    for id in [
        "view-dispatch",
        "wizard",
        "wstep-1",
        "wstep-2",
        "wstep-3",
        "wizActions",
        "backStep1",
        "backStep2",
        "toStep2",
        "toStep3",
        "launchBtn",
        "dstep-1",
        "dstep-2",
        "dstep-3",
        "search",
        "chips",
        "tree",
        "preview",
        "step1-count",
        "step2-models",
        "step2-total",
        "ip",
        "agentSel",
        "user",
        "keyless",
        "pass",
        "keyless-hint",
        "target-root",
        "step3-models",
        "step3-target",
        "step3-total",
        "ip-error",
        "user-error",
        "pass-error",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "wizard control {id} preserved"
        );
    }
    for text in [
        "dispatch-grid",
        "dispatch-side",
        "picker-search",
        "switch-row",
        "field-error",
        "step-summary",
        "preview-head",
    ] {
        assert!(html.contains(text), "wizard class {text} present");
    }
    for func in [
        "function renderTree(",
        "function renderPreview(",
        "function renderStep2List(",
        "function renderStep3(",
        "function setFieldError(",
        "function validate(",
        "function submit(",
    ] {
        assert!(html.contains(func), "wizard function {func} present");
    }
    assert!(
        !html.contains("coverHTML(")
            && html.contains("<div class=\"preview-head\"><div class=\"preview-main\">"),
        "model rows and preview drop generated covers"
    );
    assert!(
        html.contains("aria-describedby=\"ip-error\"")
            && html.contains("aria-describedby=\"user-error\"")
            && html.contains("aria-describedby=\"pass-error\"")
            && html.contains("role=\"alert\""),
        "target form errors are associated and announced"
    );
    assert!(
        html.contains("$('keyless-hint').hidden = !k")
            && html.contains("$('field-pass').hidden = k"),
        "keyless hides only password field and hint toggles via hidden"
    );
    assert!(
        html.contains("setFieldError('ip'")
            && html.contains("setFieldError('user'")
            && html.contains("setFieldError('pass'"),
        "inline validation drives field errors"
    );
    assert!(
        html.contains("登录方式") && html.contains("校验 ' + verifyCount + ' 项"),
        "review step and selected totals render real values"
    );
    assert!(
        html.contains("btn.setAttribute('aria-busy', 'true')") && html.contains("发起中…"),
        "launch button exposes loading state"
    );

    // 节点管理: 统一表 + 状态徽标 + 一次性 reveal + 复制
    assert!(
        html.contains("class=\"inline-form\"")
            && html.contains("class=\"token-reveal\" id=\"tokenReveal\"")
            && html.contains("class=\"admin-table\""),
        "node form, reveal and table containers present"
    );
    assert!(
        html.contains("function renderTokens(")
            && html.contains("statusCell")
            && html.contains("tbl-static")
            && html.contains("confirm('吊销 "),
        "node table uses shared table, status badges and confirm actions"
    );
    assert!(
        html.contains("reveal-title")
            && html.contains("reveal-token")
            && html.contains("复制凭据")
            && html.contains("复制启动命令"),
        "token reveal has one-time code block and copy actions"
    );

    // 用户管理: 表格 + 角色徽标 + 新建用户
    assert!(
        html.contains("function renderUserList(")
            && html.contains("'badge' + (u.role === 'admin' ? ' brand' : '')")
            && html.contains("<th>用户名</th><th>角色</th>"),
        "users table uses brand/neutral role badges"
    );
    for id in ["userList", "new-user", "new-pass", "addUserBtn"] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "users control {id} preserved"
        );
    }
    assert!(
        html.contains("confirm('删除用户 ' + (name || ('#' + id)) + '? 此操作不可恢复')")
            && html.contains("removeUser(u.id, u.name)"),
        "user deletion confirms with the username before deleting"
    );
    assert!(
        html.contains(".dd-body{max-height:320px;overflow:auto;padding:8px 0;}")
            && !html.contains("style=\"padding:")
            && !html.contains("style=\"margin:"),
        "inline dropdown spacing moved to CSS on the eight-level scale"
    );

    // 个人设置弹窗: 焦点陷阱/Esc 归还焦点 + aria 错误提示
    assert!(
        html.contains("modalReturnFocus = $('userBtn')")
            && html.contains("function trapFocus(")
            && html.contains("function closeAccount("),
        "modal retains focus trap and returns focus to avatar trigger"
    );
    for id in [
        "accountModal",
        "old-pass",
        "new-pass2",
        "confirm-pass",
        "accountError",
        "accountCancel",
        "accountSave",
    ] {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "account modal control {id} preserved"
        );
    }
    assert!(
        html.contains("aria-describedby=\"accountError\"")
            && html.contains("id=\"accountError\" role=\"alert\"")
            && html.contains("setAccountError")
            && html.contains("aria-invalid"),
        "account modal error uses role=alert and aria-invalid/describedby"
    );

    // 统一口径: 徽标 12/700, 步骤圆点 24, 表格行可点击修饰符, 字号全走令牌
    assert!(
        html.contains("font-size:var(--fs-caption);font-weight:700")
            && html.contains(".badge.brand")
            && html.contains(".stepper .s-dot{width:24px;height:24px")
            && html.contains(".tbl-clickable tbody tr{cursor:pointer;}"),
        "shared badge, stepper and table modifiers follow the new scale"
    );
    assert!(
        html.contains("font-size:var(--fs-num)")
            && html.contains("font-size:var(--fs-h1)")
            && html.contains("font-size:var(--fs-title)")
            && html.contains("font-size:var(--fs-display)"),
        "typography consumes scale tokens"
    );
}

#[tokio::test]
async fn index_ships_a11y_polish_and_terminology() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);
    let style_start = html.find("<style>").expect("style block");
    let style_end = html.find("</style>").expect("style close");
    let css = &html[style_start..style_end];

    // 对比度令牌: 亮色图元用 600/700, 暗色错误文本提亮到 error-300, 暗色开关滑块用 neutral-900
    for token in [
        "--sky-700:#0369A1;",
        "--sky-600:#0284C7;",
        "--success-solid:var(--success-700);",
        "--error-solid:var(--error-600);",
        "--warning-solid:var(--warning-700);",
        "--chart-queued:var(--brand-500); --chart-success:var(--success-600); --chart-verified:var(--sky-600); --chart-failed:var(--error-500); --chart-cancelled:var(--neutral-300);",
        "--switch-knob-on:var(--white);",
        "--switch-track-off:var(--neutral-400);",
        "--log-warn:var(--warning-800);",
        "--error:var(--error-300);",
        "--error-solid:var(--error-400);",
        "--switch-knob-on:var(--neutral-900);",
        "--switch-track-off:var(--neutral-500);",
        "--log-warn:var(--warning-400);",
    ] {
        assert!(html.contains(token), "contrast token {token} present");
    }
    for rule in [
        ".dot.ok{background:var(--success-solid);}",
        ".dot.err{background:var(--error-solid);}",
        ".dot.warn{background:var(--warning-solid);}",
        ".hero-fill.ok{background:var(--success-solid);}",
        ".d-track-fill.err{background:var(--error-solid);}",
        ".sw input:checked + .sw-track .sw-knob{left:14px;background:var(--switch-knob-on);}",
        ".log-warn .log-lv,.log-warn .log-msg{color:var(--log-warn);}",
        "input::placeholder,textarea::placeholder{color:var(--text-subtle);}",
        ".wl-track{flex:1;height:12px;border-radius:var(--radius-pill);background:var(--surface);box-shadow:inset 0 0 0 1px var(--border);overflow:hidden;min-width:40px;}",
    ] {
        assert!(html.contains(rule), "contrast wiring {rule} present");
    }
    let rule_uses = |selector: &str, token: &str| -> bool {
        css.match_indices(selector).any(|(i, _)| {
            let rest = &css[i..];
            let end = rest.find('}').unwrap_or(rest.len());
            rest[..end].contains(token)
        })
    };
    for selector in [
        ".login-foot",
        ".nav-group-label",
        ".srow .s-label",
        ".ver",
        ".search-group-label",
        ".notif-time",
        ".notif-more",
        ".hero-exec .k",
        ".legend-pct",
        ".compact-row .c-meta",
        ".kcard-foot",
    ] {
        assert!(
            rule_uses(selector, "color:var(--text-muted)"),
            "information text {selector} uses text-muted instead of text-subtle"
        );
    }

    // 详情日志工具条统一 chip-sm, 阶段 chip 用 hidden 属性, 时间轴只保留顶栏色条 + 主文本
    assert!(html.contains(".chip-sm{height:28px;padding:0 12px;font-size:var(--fs-caption);}"));
    assert!(!css.contains(".d-log-tools .chip"));
    assert!(!css.contains(".d-phase-chip"));
    assert!(html.contains("id=\"detailPhaseChip\" title=\"清除阶段过滤\" hidden"));
    assert!(html.contains("chip.hidden = false") && html.contains("chip.hidden = true"));
    assert!(
        html.contains(
            ".d-readings{display:flex;flex-wrap:wrap;align-items:center;gap:8px 16px;font-family:var(--font-mono);font-size:var(--fs-num);font-weight:500;line-height:20px;color:var(--text-muted);"
        ),
        "detail readings use 13px/500 num size"
    );
    assert!(html.contains(".phase-seg.completed .phase-sub{color:var(--text-primary);}"));
    assert!(html.contains(
        ".phase-seg.active .phase-label,.phase-seg.active .phase-sub{color:var(--text-primary);font-weight:700;}"
    ));
    assert!(html.contains(
        ".phase-seg.completed::before,.phase-seg.active::before{background:var(--brand);}"
    ));
    assert!(html.contains("height:2px"));
    assert!(html.contains(
        ".phase-seg.selected{border-color:var(--brand);box-shadow:inset 0 0 0 2px var(--brand);}"
    ));
    assert!(
        !css.contains(".phase-seg.selected .phase-label"),
        "selected phase keeps primary label contrast instead of overriding to brand"
    );

    // 点击态与可点击表修饰: 静态表无 hover 高亮, :active 反馈只在可点卡片
    assert!(html.contains(".tbl-clickable tbody tr:hover{background:var(--surface-sunken);}"));
    assert!(!css.contains(".tbl tbody tr:hover"));
    assert!(html.contains(".tbl-static tbody tr{cursor:default;}"));
    assert!(html.contains(".hero:active{background:var(--surface-sunken);}"));
    assert!(html.contains(".kcard:active{background:var(--surface-sunken);}"));
    assert!(html.contains(".segmented button:disabled{"));
    assert!(html.contains(".segmented button[aria-pressed=\"true\"]:disabled{"));

    // 语义角色: toast 状态区, 开关 role=switch, 搜索下拉 listbox, 模型树原生按钮排序与查看
    assert!(html.contains("id=\"toast\" role=\"status\" aria-live=\"polite\" aria-atomic=\"true\""));
    assert!(html.contains("id=\"keyless\" role=\"switch\""));
    assert!(html.contains("id=\"detailLogFollow\" role=\"switch\""));
    assert!(html.contains("<input type=\"checkbox\" role=\"switch\" "));
    assert!(html.contains("id=\"searchDrop\" role=\"listbox\""));
    assert!(html.contains("role=\"option\" aria-selected=\"false\" id=\"search-opt-'"));
    assert!(html.contains("setAttribute('aria-selected', active ? 'true' : 'false')"));
    assert!(html.contains("gs.setAttribute('aria-activedescendant', current.id)"));
    assert!(html.contains("gs.removeAttribute('aria-activedescendant')"));
    assert!(html.contains("'<button type=\"button\" class=\"notif-item linkable\" data-task=\"'"));
    assert!(html
        .contains(".notif-item.linkable{cursor:pointer;width:100%;background:none;border:none;"));
    assert!(html.contains("class=\"tree-head\""));
    assert!(html.contains("class=\"th-sort\" data-sort=\"'") && html.contains("aria-label=\"按"));
    assert!(html.contains("class=\"model-check\""));
    assert!(html.contains("class=\"mbody model-view\""));
    assert!(html.contains(
        ".model-check{display:flex;align-items:center;justify-content:flex-start;width:44px;height:44px;flex:none;cursor:pointer;}"
    ));
    assert!(html.contains("if(e.target.closest('.model-check') || e.target.closest('input[type=\"checkbox\"]')){ return; }"));

    // 表单校验: 输入时不显红字, blur/下一步才显; 新建用户与生成凭据走字段级 alert + 提交中禁用
    assert!(html.contains("$('ip').addEventListener('input', validate);"));
    assert!(html.contains(
        "$('ip').addEventListener('blur', function(){ targetTouched.ip = true; validate(); });"
    ));
    assert!(
        html.contains("targetTouched.ip = true;") && html.contains("targetTouched.user = true;")
    );
    assert!(!html.contains("$('ip').addEventListener('input', function(){ targetTouched"));
    for id in ["new-user-error", "new-pass-error", "genTokenError"] {
        assert!(
            html.contains(&format!("id=\"{id}\" role=\"alert\" hidden")),
            "inline error container {id} is an alert"
        );
    }
    for attr in [
        "aria-describedby=\"new-user-error\"",
        "aria-describedby=\"new-pass-error\"",
        "aria-describedby=\"genTokenError\"",
    ] {
        assert!(
            html.contains(attr),
            "field error association {attr} present"
        );
    }
    assert!(html.contains("setFieldError('new-user', 'new-user-error', !name, '请填写用户名')"));
    assert!(html.contains(
        "setFieldError('genTokenAgent', 'genTokenError', true, '请填写该凭据绑定的调度器 ID')"
    ));
    assert!(
        html.contains("btn.textContent = '添加中…'")
            && html.contains("btn.textContent = '生成中…'")
    );
    assert!(html.contains("userSubmitting = false") && html.contains("tokenSubmitting = false"));
    assert!(html.contains("void err.offsetWidth;") && html.contains("void e.offsetWidth;"));

    // Esc 焦点归还触发钮 (搜索框/铃铛/头像); 搜索下拉 Tab 不逃逸
    assert!(html.contains("closeDrops(); $('userBtn').focus();"));
    assert!(html.contains("closeDrops(); $('notifBtn').focus();"));
    assert!(html.contains(
        "if(window.innerWidth <= 768 && gsToggle){ gsToggle.focus(); } else { gs.focus(); }"
    ));
    assert!(html.contains("id=\"globalSearchToggle\""));
    assert!(html.contains(".gs-toggle{display:none;}"));
    assert!(!html.contains("closeDrops(); gs.blur();"));
    assert!(html.contains("if(e.key === 'Tab' && searchDropOpen){"));

    // 术语统一: 用户可见文案不再出现 agent 字样, 统一为调度器/调度器 ID
    for banned in [
        "Agent ID",
        "调度器 (agent)",
        "为每个 agent",
        "agent 机器",
        "该 agent",
        "源节点",
    ] {
        assert!(
            !html.contains(banned),
            "banned visible term {banned} absent"
        );
    }
    for visible in [
        "调度器 ID",
        "为每个调度器生成一个后, 调度器只认这些凭据",
        "在调度器所在机器上执行 (IMS_MODEL_ROOT 在调度器所在机器上按实际路径填写):",
        "该调度器将立即失去接入权限",
    ] {
        assert!(
            html.contains(visible),
            "unified dispatcher wording {visible} present"
        );
    }
}

#[tokio::test]
async fn index_removes_decorative_model_covers() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);

    // 装饰性马赛克封面, 平台角标, 令牌与 CSS 全部移除
    for banned in [
        "function coverHTML(",
        "function fnv1a(",
        "cover-grid",
        "cover-sm",
        "hero-cover",
        "cover-tag",
        "cov-0",
        "cov-1",
        "cov-2",
        "cov-3",
        "cov-4",
        "--cover-1",
        "--cover-2",
        "--cover-3",
        "--cover-4",
    ] {
        assert!(
            !html.contains(banned),
            "decorative cover token or code {banned} removed"
        );
    }
    for selector in [
        ".hero-cover{",
        ".cover-grid",
        ".cover-tag",
        ".cov-0",
        ".model-row .cover-grid",
        ".m-row .cover-grid",
        ".preview-head .cover-grid",
    ] {
        assert!(
            !html.contains(selector),
            "decorative cover CSS selector {selector} removed"
        );
    }

    // hero 保持 hero-body 单列 hero-info; 平台来源文本仍可见
    assert!(
        html.contains("<div class=\"hero-body\">")
            && html.contains("<div class=\"hero-info\">")
            && html.contains("'<div class=\"hero-meta\"><span>' + esc(platform) + '</span>"),
        "hero body keeps info column and platform meta without cover"
    );
    // 向导模型行, 详情卡与已选/复核列表保留平台来源文字
    assert!(
        html.contains("(m.platform ? '<span class=\"plat-tag\">'+esc(m.platform)+'</span>' : '')"),
        "tree model meta keeps platform tag"
    );
    assert!(
        html.contains(
            "(m.platform ? '<span class=\"badge brand\">来源: '+esc(m.platform)+'</span>' : '')"
        ),
        "preview keeps source badge"
    );
    assert!(
        html.contains(
            "(m.platform ? ' · <span class=\"plat-tag\">'+esc(m.platform)+'</span>' : '')"
        ),
        "step 2 and step 3 meta keep platform tag"
    );
    assert!(
        html.contains("meta.push(m.platform || '默认仓库');"),
        "task detail model meta keeps platform text"
    );
}

#[tokio::test]
async fn index_ships_notification_read_state() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);

    // 通知已读状态: localStorage 键, 纯函数块, 徽标计数与打开面板标记已读的接线
    for needle in [
        "var NOTIF_READ_KEY = 'ims.notifRead';",
        "/* notif-read pure helpers start */",
        "/* notif-read pure helpers end */",
        "function notifReadLoad(",
        "function notifReadSave(",
        "function notifReadPrune(",
        "function notifReadUnread(",
        "function notifReadMark(",
        "notifRead = notifReadLoad(window.localStorage, NOTIF_READ_KEY);",
        "function notifData(",
        "'task:' + t.id",
        "'repo:unreachable'",
        "'agent:' + a.agent",
        "function pruneNotifRead(",
        "pruneNotifRead(data.keys)",
        "updateNotifBadge(data.keys)",
        "function markNotificationsRead(",
        "renderNotifications();\n        markNotificationsRead();",
        "notifLoaded.tasks = true;",
        "notifLoaded.agents = true;",
        "notifLoaded.status = true;",
        "notifLoaded.status = false;",
        "statusTimer = setInterval(function(){ refreshStatus(); loadAgents(); }, 30000);",
    ] {
        assert!(
            html.contains(needle),
            "notification read-state wiring {needle} present"
        );
    }

    // 纯逻辑在 node 中直接执行 (测试提取页面同一份函数, 不复制实现):
    // 未读 -> 打开已读 -> 刷新保留 -> 新告警 -> 消失清已读 -> 复发重新提醒
    let start_marker = "/* notif-read pure helpers start */";
    let end_marker = "/* notif-read pure helpers end */";
    let start = html.find(start_marker).expect("helper block start");
    let end = html.find(end_marker).expect("helper block end") + end_marker.len();
    let block = &html[start..end];
    let script = format!(
        r#"
{block}
function assert(c, m) {{ if(!c) throw new Error(m); }}
function memStorage() {{
  const m = new Map();
  return {{
    getItem: (k) => m.has(k) ? m.get(k) : null,
    setItem: (k, v) => {{ m.set(k, String(v)); }}
  }};
}}
const key = 'ims.notifRead';
const s = memStorage();

// fresh storage: all current alerts unread
let read = notifReadLoad(s, key);
const active = ['task:1', 'repo:unreachable', 'agent:net-a'];
assert(notifReadUnread(read, active) === 3, 'fresh storage should have 3 unread alerts');

// opening panel marks currently listed alerts read and persists
assert(notifReadMark(read, active) === true, 'mark should report change');
assert(notifReadUnread(read, active) === 0, 'alerts should be read after opening');
notifReadSave(s, key, read);

// reload persistence: re-read the same localStorage contents
let reloaded = notifReadLoad(s, key);
assert(notifReadUnread(reloaded, active) === 0, 'read state should survive reload');
assert(Object.keys(reloaded).length === 3, 'all read keys persisted');

// new alert (new failed task) shows badge again
const withNew = active.concat(['task:2']);
assert(notifReadUnread(reloaded, withNew) === 1, 'new alert should be unread');
notifReadMark(reloaded, withNew);
notifReadSave(s, key, reloaded);
assert(notifReadUnread(reloaded, withNew) === 0, 'new alert read after opening');
assert(notifReadUnread(notifReadLoad(s, key), withNew) === 0, 'new read key persisted');

// disappeared alerts clear their read state; active ones keep it
const loaded = {{ tasks: true, agents: true, status: true }};
let pruned = notifReadLoad(s, key);
assert(notifReadPrune(pruned, ['task:2'], loaded) === true, 'prune should report change');
assert(!pruned['task:1'] && !pruned['repo:unreachable'] && !pruned['agent:net-a'], 'disappeared alerts cleared');
assert(pruned['task:2'] === true, 'still-active alert keeps read state');
notifReadSave(s, key, pruned);

// recurrence: repository unreachable again and dispatcher offline again re-alert
const recurring = ['task:2', 'repo:unreachable', 'agent:net-a'];
assert(notifReadUnread(notifReadLoad(s, key), recurring) === 2, 'recurring disappeared alerts should be unread');

// task deleted clears read state and new task alerts again
let afterTaskDelete = notifReadLoad(s, key);
notifReadPrune(afterTaskDelete, ['repo:unreachable', 'agent:net-a'], loaded);
notifReadSave(s, key, afterTaskDelete);
assert(!notifReadLoad(s, key)['task:2'], 'deleted task read key cleared');
assert(notifReadUnread(notifReadLoad(s, key), ['repo:unreachable', 'agent:net-a', 'task:3']) === 3, 'new task plus recurrence unread');

// dispatcher back online clears its read key, next offline alerts again
let agentRound = {{ 'repo:unreachable': true, 'agent:net-a': true }};
notifReadPrune(agentRound, ['repo:unreachable'], loaded);
assert(!agentRound['agent:net-a'], 'online dispatcher read key cleared');
assert(notifReadUnread(agentRound, ['repo:unreachable', 'agent:net-a']) === 1, 'dispatcher offline recurrence unread');

// partial reload: not-yet-loaded sources must not prune their keys
const s2 = memStorage();
notifReadSave(s2, key, {{ 'task:9': true, 'repo:unreachable': true, 'agent:x': true }});
let partial = notifReadLoad(s2, key);
assert(notifReadPrune(partial, [], {{ tasks: false, agents: false, status: false }}) === false, 'no prune before load');
assert(notifReadUnread(partial, ['task:9', 'repo:unreachable', 'agent:x']) === 0, 'keys survive partial reload');
notifReadPrune(partial, ['task:9'], {{ tasks: true, agents: false, status: false }});
assert(partial['task:9'] && partial['repo:unreachable'] && partial['agent:x'], 'only loaded category pruned');
notifReadPrune(partial, [], loaded);
assert(Object.keys(partial).length === 0, 'disappeared alerts cleared after all sources load');

// corrupt storage falls back to empty
s2.setItem(key, '{{bad');
assert(Object.keys(notifReadLoad(s2, key)).length === 0, 'corrupt storage tolerated');
console.log('notif read state logic ok');
"#
    );
    let output = match std::process::Command::new("node")
        .arg("-e")
        .arg(&script)
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("node not found; skipping extracted notification logic check");
            return;
        }
        Err(e) => panic!("failed to run node: {e}"),
    };
    assert!(
        output.status.success(),
        "notification read-state logic failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn index_ships_notification_unread_inbox() {
    let app = test_app(test_state());
    let resp = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&body);

    // 未读收件箱: 仅渲染未读, 打开快照当前未读批次, 关闭清空快照, 空态带提示
    for needle in [
        "var notifOpenSnapshot = null;",
        "function notifData(onlyUnread){",
        "if(onlyUnread){",
        "!notifRead['task:' + t.id]",
        "!notifRead['repo:unreachable']",
        "!notifRead['agent:' + a.agent]",
        "function notifMergeOpen(",
        "notifOpenSnapshot = { items: unread.items, keys: unread.keys, moreFailed: unread.moreFailed };",
        "notifMergeOpen(notifOpenSnapshot.items, unread.items)",
        "notifOpenSnapshot = null;",
        "暂无未读消息",
        "已读告警仍在任务看板 / 节点管理 / 侧栏状态可见",
        "keys: ['task:' + t.id]",
        "keys: ['repo:unreachable']",
        "agents: offline.map(function(a){ return {name:a.agent, key:'agent:' + a.agent}; })",
    ] {
        assert!(
            html.contains(needle),
            "notification unread inbox wiring {needle} present"
        );
    }

    // 面板打开期间的视图合并纯逻辑在 node 中执行 (提取页面同一份函数)
    let start_marker = "/* notif-read pure helpers start */";
    let end_marker = "/* notif-read pure helpers end */";
    let start = html.find(start_marker).expect("helper block start");
    let end = html.find(end_marker).expect("helper block end") + end_marker.len();
    let block = &html[start..end];
    let script = format!(
        r#"
{block}
function assert(c, m) {{ if(!c) throw new Error(m); }}
const snapTask = {{ kind:'task', id:1, keys:['task:1'], title:'old task' }};
const snapRepo = {{ kind:'repo', keys:['repo:unreachable'], title:'old repo' }};
const newTask = {{ kind:'task', id:2, keys:['task:2'], title:'new task' }};

// closed/reopened panels use unread-only items; open panel keeps snapshot batch visible
assert(notifMergeOpen([], []).length === 0, 'empty snapshot + no unread is empty');
assert(notifMergeOpen([], [newTask]).length === 1, 'empty snapshot shows new unread');
assert(notifMergeOpen([snapTask, snapRepo], []).length === 2, 'snapshot stays visible while open even after read');

// open panel: snapshot batch + newly arrived unread items
let merged = notifMergeOpen([snapTask, snapRepo], [newTask]);
assert(merged.length === 3, 'snapshot batch plus new unread item');
assert(merged[0].title === 'old task' && merged[1].title === 'old repo' && merged[2].title === 'new task', 'snapshot first then unread');

// recurrence of a snapshot key while open: no duplicate card, unread item wins
const recurringRepo = {{ kind:'repo', keys:['repo:unreachable'], title:'repo again' }};
merged = notifMergeOpen([snapTask, snapRepo], [recurringRepo]);
assert(merged.length === 2, 'recurring snapshot key not duplicated');
assert(merged.filter(x => x.keys.includes('repo:unreachable')).length === 1, 'one repo card');
assert(merged.find(x => x.keys.includes('repo:unreachable')).title === 'repo again', 'unread recurrence renders as new unread');
assert(merged.find(x => x.keys.includes('task:1')).title === 'old task', 'other snapshot stays visible');

// grouped offline agents: only recurred agents move to the unread item
const snapAgents = {{ kind:'agents', keys:['agent:a', 'agent:b'], agents:[{{name:'a', key:'agent:a'}}, {{name:'b', key:'agent:b'}}], title:'agents' }};
const newAgents = {{ kind:'agents', keys:['agent:b'], agents:[{{name:'b', key:'agent:b'}}], title:'agents' }};
merged = notifMergeOpen([snapTask, snapAgents], [newAgents]);
assert(merged.length === 3, 'snapshot task + remaining snapshot agent + unread agent');
const snapAgentItem = merged.find(x => x.kind === 'agents' && x.keys.includes('agent:a'));
assert(snapAgentItem && snapAgentItem.text === 'a', 'snapshot agent group keeps only non-recurring agent');
assert(merged.filter(x => x.kind === 'agents' && x.keys.includes('agent:b')).length === 1, 'recurred agent only in unread item');
const newAgentItem = merged.find(x => x.kind === 'agents' && x.keys.includes('agent:b'));
assert(newAgentItem === newAgents, 'unread agent item passed through');

// all snapshot agents recurred: snapshot group dropped
merged = notifMergeOpen([snapAgents], [newAgents, {{ kind:'agents', keys:['agent:a'], agents:[{{name:'a', key:'agent:a'}}], title:'agents' }}]);
assert(merged.length === 2 && merged.every(x => x !== snapAgents), 'fully recurred snapshot agent group dropped');

// per-agent read/unread filtering in full data uses notifRead keys (static helper contract)
assert(typeof notifReadUnread === 'function', 'read helper present');
assert(notifReadUnread({{ 'task:1': true }}, ['task:1', 'task:2']) === 1, 'unread counter still works');
console.log('notification unread inbox logic ok');
"#
    );
    let output = match std::process::Command::new("node")
        .arg("-e")
        .arg(&script)
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("node not found; skipping extracted notification inbox check");
            return;
        }
        Err(e) => panic!("failed to run node: {e}"),
    };
    assert!(
        output.status.success(),
        "notification unread inbox logic failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn has_hex_color(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            if j - i - 1 >= 3 {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[tokio::test]
async fn list_models_returns_shape() {
    let app = test_app(test_state());
    report_catalog(&app).await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // merged view is sorted by author/name, not insertion order
    let qwen = arr
        .iter()
        .find(|m| m["author"] == "Qwen")
        .expect("Qwen row");
    assert!(qwen.get("name").is_some());
    assert!(qwen.get("size_bytes").is_some());
    assert!(qwen.get("files").is_some());
    assert!(qwen.get("anchored").is_some());
    assert_eq!(qwen["anchored"], true);
    let cpmb = arr
        .iter()
        .find(|m| m["author"] == "OpenBMB")
        .expect("OpenBMB row");
    assert_eq!(cpmb["anchored"], false);
}
