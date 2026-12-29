//! 宿主 java-debug 重定义类之后的桥接：插件不重复重定义，只把刷新请求交给同项目 JVM 里的 Echo Agent。
//! 事件契约（OpenIDEA 1.23）：java-classes-redefined，负载 {session, config, classes, error}。
use super::*;
use openidea_plugin::{Event, EventKind, NotificationAction, NotificationLevel};
use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

/// Echo Agent 在 refresh-only 模式下轮询的请求文件，相对项目根目录。
pub(super) const REFRESH_REQUEST: &str = ".echo-agent/refresh-request.json";
/// Echo Agent 写入的运行状态与刷新回执。
const AGENT_STATUS: &str = ".echo-agent/status.json";
const STATE_PREFIX: &str = "redefined:project:";
/// 同一项目开多个窗口时同一事件会被投递多次，这个时间窗内的完全相同事件只处理一次。
const DUPLICATE_WINDOW_MS: u64 = 3_000;
/// 持久化保留的最近重载记录条数（包含失败）。
const HISTORY_LIMIT: usize = 8;
/// 自动 Mapper XML 刷新请求类型；Agent 只校验 target/seq，kind 仅供插件区分反馈。
const AUTO_MAPPER_KIND: &str = "auto-mapper";
/// 自动 Mapper 刷新等待回执超时（毫秒）；超时后提示可手动重试，不自动停服。
const AUTO_MAPPER_TIMEOUT_MS: u64 = 15_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Payload {
    #[serde(default)]
    pub(super) session: String,
    #[serde(default)]
    pub(super) config: Option<String>,
    #[serde(default)]
    pub(super) classes: Vec<String>,
    #[serde(default)]
    pub(super) error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RequestRecord {
    /// 单调递增的请求序号，Agent 以严格递增的序号拒绝重放或旧请求。
    seq: u64,
    /// 说明本次请求已写入文件；Spring 刷新是否成功由 Agent 的 status.json 回执记录。
    note: String,
    /// 目标 Echo Agent UUID；旧格式存储缺此字段时不能据此显示刷新结果。
    #[serde(default)]
    target: String,
    #[serde(default)]
    at: u64,
    #[serde(default)]
    kind: String,
    /// 触发自动 Mapper 刷新的成功编译序号；同一序号重复处理不重复发送请求。
    #[serde(default)]
    change_seq: Option<u64>,
    /// 触发本次自动 Mapper 刷新的变更开始时间（毫秒时间戳），用于计算变更到回执总耗时。
    #[serde(default)]
    change_at: Option<u64>,
}

/// 自动 Mapper XML 刷新请求结果；requested 只表示请求已写入，不代表已生效。
#[derive(Debug, Clone)]
pub(super) struct AutoMapperResult {
    pub(super) message: String,
    pub(super) requested: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    session: String,
    config: Option<String>,
    classes: Vec<String>,
    error: Option<String>,
    at: u64,
    #[serde(default)]
    request: Option<RequestRecord>,
    /// 最近若干次宿主重定义结果（旧→新），新版本默认空以兼容旧存储。
    #[serde(default)]
    history: Vec<HistoryEntry>,
    /// 最近一次宿主重定义成功但未自动刷新 Spring 的原因（无 Agent、无可信绑定等）。
    #[serde(default)]
    not_refreshed: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HistoryEntry {
    session: String,
    config: Option<String>,
    classes: Vec<String>,
    error: Option<String>,
    at: u64,
}

/// 供控制台展示的最近重载记录（按时间新→旧）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Record {
    pub(super) session: String,
    pub(super) config: Option<String>,
    pub(super) classes: usize,
    pub(super) error: Option<String>,
    pub(super) at: u64,
}

#[derive(Debug, Clone)]
struct AgentStatus {
    session: String,
    pid: String,
    mode: String,
    state: String,
    message: String,
    request_target: String,
    request_seq: u64,
    pending_failures: usize,
    pending_restart: bool,
    refresh_ms: u64,
    spring_ms: u64,
    xml_ms: u64,
    updated_at: u64,
    last_reload_at: u64,
    /// 新版 Agent 的 status.json 始终带 request_target/request_seq 回执字段；旧版协议缺字段时禁止发送请求。
    receipts_supported: bool,
}

#[derive(Debug, Clone)]
enum AgentProbe {
    Missing,
    Stopped,
    Invalid(String),
    Running(AgentStatus),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FeedbackKind {
    NoAgent,
    Error,
    RestartRequired,
    Legacy,
    Waiting,
    Refreshed,
    Skipped,
    JvmOnly,
    Idle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RefreshFeedback {
    pub(super) kind: FeedbackKind,
    pub(super) text: String,
}

impl RefreshFeedback {
    fn labeled(&self) -> String {
        let label = match self.kind {
            FeedbackKind::NoAgent => "无 Agent",
            FeedbackKind::Error => "错误",
            FeedbackKind::RestartRequired => "需要重启服务",
            FeedbackKind::Legacy => "Agent 版本过旧",
            FeedbackKind::Waiting => "等待",
            FeedbackKind::Refreshed => "已刷新",
            FeedbackKind::Skipped => "无需刷新",
            FeedbackKind::JvmOnly => "仅 JVM 已更新",
            FeedbackKind::Idle => "空闲",
        };
        if self.text.trim() == label { return format!("[{label}]"); }
        // 文本本身常以「无 Agent：」「错误：」开头；合并标签前缀，避免同一提示重复出现两次。
        if let Some(rest) = self.text.strip_prefix(label).and_then(|text| text.strip_prefix('：')) {
            format!("[{label}] {rest}")
        } else {
            format!("[{label}] {}", self.text)
        }
    }
}

fn push_history(history: &mut Vec<HistoryEntry>, session: &str, config: &Option<String>, classes: &[String], error: Option<String>, at: u64) {
    history.push(HistoryEntry {
        session: session.to_owned(),
        config: config.clone(),
        classes: classes.to_vec(),
        error,
        at,
    });
    if history.len() > HISTORY_LIMIT {
        let overflow = history.len() - HISTORY_LIMIT;
        history.drain(0..overflow);
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[cfg(test)]
fn state_key(root: &str) -> String {
    scoped_key(STATE_PREFIX, root)
}

fn read_state(root: &str) -> Result<Option<State>, Error> {
    let Some(json) = scoped_get(STATE_PREFIX, root)? else { return Ok(None); };
    serde_json::from_str(&json).map(Some).map_err(|e| Error::Failed(e.to_string()))
}

fn save_state(root: &str, state: &State) -> Result<(), Error> {
    scoped_set(STATE_PREFIX, root, &serde_json::to_string(state).map_err(|e| e.to_string())?)
}

fn session_label(session: &str) -> &str {
    let trimmed = session.trim();
    if trimmed.is_empty() { "（未知会话）" } else { trimmed }
}

/// 激活时订阅宿主重定义成功事件（要求宿主 API 1.23+，由 SDK 在 subscribe 内校验）。
pub(super) fn subscribe() -> Result<(), Error> {
    host::subscribe(EventKind::JavaClassesRedefined)
}

/// 规范化负载：去掉空类名并去重，保留稳定顺序。
pub(super) fn normalize(payload: &Payload) -> Payload {
    let classes: Vec<String> = payload.classes.iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let error = payload.error.as_deref().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned);
    let config = payload.config.as_deref().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned);
    Payload { session: payload.session.trim().to_owned(), config, classes, error }
}

fn probe_agent(p: &Project) -> Result<AgentProbe, Error> {
    let exists = match p.exists(AGENT_STATUS) {
        Ok(v) => v,
        Err(e) => return Ok(AgentProbe::Invalid(format!("无法检查 Agent 状态文件：{e}"))),
    };
    if !exists { return Ok(AgentProbe::Missing); }
    let raw = match p.read_file(AGENT_STATUS) {
        Ok(v) => v,
        Err(e) => return Ok(AgentProbe::Invalid(format!("无法读取 Agent 状态文件：{e}"))),
    };
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return Ok(AgentProbe::Invalid(format!("status.json 解析失败：{e}"))),
    };
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or("").trim().to_owned();
    let session = text("session");
    let state = text("state");
    if state == "stopped" { return Ok(AgentProbe::Stopped); }
    if session.is_empty() { return Ok(AgentProbe::Invalid("status.json 缺少 Echo Agent UUID".into())); }
    let receipts_supported = value.get("request_target").is_some_and(|v| v.is_string())
        && value.get("request_seq").is_some_and(|v| v.is_u64() || v.is_string());
    let request_seq = value.get("request_seq").and_then(|v| {
        v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
    }).unwrap_or(0);
    let pending_failures = value.get("pending_failures").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let pending_restart = value.get("pending_restart").and_then(|v| v.as_bool()).unwrap_or(false);
    let timing_ms = |key: &str| value.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    Ok(AgentProbe::Running(AgentStatus {
        session,
        pid: text("pid"),
        mode: text("mode"),
        state,
        message: text("message"),
        request_target: text("request_target"),
        request_seq,
        pending_failures,
        pending_restart,
        refresh_ms: timing_ms("refresh_ms"),
        spring_ms: timing_ms("spring_ms"),
        xml_ms: timing_ms("xml_ms"),
        updated_at: timing_ms("updated_at"),
        last_reload_at: timing_ms("last_reload_at"),
        receipts_supported,
    }))
}

fn refresh_mode_supported(mode: &str) -> bool {
    mode.eq_ignore_ascii_case("refresh-only") || mode.eq_ignore_ascii_case("reload")
}

/// debug 宿主手动刷新可走的真实 MyBatisXmlReloader 前提：同项目存在新版 refresh-only Echo Agent。
/// 即使旧 Agent 残留 pending_restart/失败或复杂 XML 回执，也只提示手动刷新/重启；插件只读状态文件，不自动写请求也不自动停服。
pub(super) fn refresh_only_agent_ready(root: &str) -> bool {
    let Some(p) = project_for_root(root) else { return false; };
    matches!(
        probe_agent(&p),
        Ok(AgentProbe::Running(agent))
            if agent.receipts_supported
                && agent.mode.eq_ignore_ascii_case("refresh-only")
    )
}

/// 面板状态点只依据真实的状态文件；没有文件或已停止时不声称 Agent 正在运行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentPresence {
    Missing,
    Stopped,
    Running,
    Reloaded,
    Partial,
    RestartRequired,
    Legacy,
    Failed,
    Invalid,
}

pub(super) fn agent_presence(root: &str) -> AgentPresence {
    let Some(p) = project_for_root(root) else { return AgentPresence::Missing; };
    match probe_agent(&p) {
        Ok(AgentProbe::Missing) => AgentPresence::Missing,
        Ok(AgentProbe::Stopped) => AgentPresence::Stopped,
        Ok(AgentProbe::Running(status)) if !status.receipts_supported => AgentPresence::Legacy,
        Ok(AgentProbe::Running(status)) => match status.state.as_str() {
            "partial_reload" => AgentPresence::Partial,
            "reloaded" if status.pending_restart || status.pending_failures > 0 => AgentPresence::Partial,
            "reloaded" => AgentPresence::Reloaded,
            "restart_required" => AgentPresence::RestartRequired,
            "reload_failed" | "refresh_failed" | "error" => AgentPresence::Failed,
            _ => AgentPresence::Running,
        },
        Ok(AgentProbe::Invalid(_)) | Err(_) => AgentPresence::Invalid,
    }
}

/// 只有支持回执字段的新版 Agent 真正运行，才认为旧的等待重启提示已经失效。
pub(super) fn new_agent_effective(root: &str) -> bool {
    let Some(p) = project_for_root(root) else { return false; };
    matches!(probe_agent(&p), Ok(AgentProbe::Running(agent)) if agent.receipts_supported)
}

/// 若 status.json 仍报告某 JVM 在线，返回其 PID 供打包失败/锁文件提示使用。
pub(super) fn running_agent_pid(root: &str) -> Option<String> {
    let p = project_for_root(root)?;
    match probe_agent(&p) {
        Ok(AgentProbe::Running(agent)) if !agent.pid.trim().is_empty() => Some(agent.pid.trim().to_owned()),
        _ => None,
    }
}

/// 旧 refresh-only 协议的 Agent 详情（UUID 与原始错误/消息只放在“详情”，面板主文案保持简短）。
pub(super) fn legacy_protocol(root: &str) -> Option<(String, String)> {
    let p = project_for_root(root)?;
    match probe_agent(&p) {
        Ok(AgentProbe::Running(agent)) if !agent.receipts_supported => {
            let raw = if agent.message.is_empty() {
                format!("state={}", if agent.state.is_empty() { "未知" } else { agent.state.as_str() })
            } else {
                agent.message
            };
            Some((agent.session, raw))
        }
        _ => None,
    }
}

fn next_seq(previous: Option<&State>, now: u64) -> u64 {
    previous.and_then(|s| s.request.as_ref()).map(|r| r.seq).unwrap_or(0).max(now).saturating_add(1)
}

/// 宿主重定义事件只更新近期宿主结果，不覆盖尚未结算的自动 Mapper 刷新请求及其回执。
fn preserved_auto_request(previous: Option<&State>) -> Option<RequestRecord> {
    previous.and_then(|s| s.request.clone()).filter(|r| r.kind == AUTO_MAPPER_KIND)
}

fn write_request(
    p: &Project,
    seq: u64,
    target: &str,
    config: &Option<String>,
    classes: &[String],
    kind: &str,
) -> Result<(), Error> {
    let request = serde_json::json!({
        "seq": seq,
        "target": target,
        "config": config,
        "classes": classes,
        "error": serde_json::Value::Null,
        "kind": kind,
        "at": now_ms(),
    });
    let text = serde_json::to_string_pretty(&request).map_err(|e| e.to_string())?;
    p.write_file(REFRESH_REQUEST, &text)?;
    Ok(())
}

fn not_refreshed_reason(probe: &AgentProbe) -> String {
    match probe {
        AgentProbe::Missing => "无 Agent：未检测到运行中的 Echo Agent".into(),
        AgentProbe::Stopped => "无 Agent：Echo Agent 已停止".into(),
        AgentProbe::Invalid(e) => format!("错误：Echo Agent 状态文件无效：{e}"),
        AgentProbe::Running(agent) if !agent.receipts_supported => {
            "Agent 版本过旧".into()
        }
        AgentProbe::Running(agent) if !refresh_mode_supported(&agent.mode) => {
            format!("错误：当前 Echo Agent 模式不支持刷新（mode={}）", if agent.mode.is_empty() { "未知" } else { agent.mode.as_str() })
        }
        AgentProbe::Running(_) => "SDK 暂无可靠宿主 session 到 JVM 映射，不自动发送刷新请求，请手动执行「刷新 Spring（当前 Agent）」".into(),
    }
}

fn legacy_feedback(request: Option<&RequestRecord>, agent: &AgentStatus) -> RefreshFeedback {
    let _ = (request, agent);
    RefreshFeedback {
        kind: FeedbackKind::Legacy,
        text: "Agent 版本过旧".into(),
    }
}

fn effective_not_refreshed(reason: &str, probe: &AgentProbe) -> String {
    if let AgentProbe::Running(agent) = probe {
        if !agent.receipts_supported {
            return "Agent 版本过旧".into();
        }
        if reason.starts_with("无 Agent") || reason.starts_with("错误") {
            return format!("历史停止原因已被新 status.json 取代（当前 Echo Agent {} 已运行）", agent.session);
        }
    }
    reason.to_owned()
}

/// 处理一批事件。只接管配置为 debug 引擎且已启用的项目；其他引擎（echo/hotswap/jrebel）自己负责重定义与刷新。
pub(super) fn events(events: &[Event], ctx: &Invocation) {
    let Some(p) = ctx.project() else { return; };
    let result = (|| -> Result<(), Error> {
        let root = p.root()?;
        let Some(c) = load(&root)? else { return Ok(()); };
        if !c.enabled || c.engine != "debug" { return Ok(()); }
        for event in events {
            let Event::Other { kind, data } = event else { continue; };
            if kind != "java-classes-redefined" { continue; }
            let payload: Payload = serde_json::from_str(data).map_err(|e| format!("java-classes-redefined 负载解析失败：{e}"))?;
            let payload = normalize(&payload);
            handle(&p, &root, &payload)?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = host::notify_with_actions(
            NotificationLevel::Error,
            "类重定义事件失败",
            &e.to_string(),
            &[NotificationAction::new("查看记录", "reload-status")],
        );
    }
}

fn handle(p: &Project, root: &str, payload: &Payload) -> Result<(), Error> {
    let previous = read_state(root)?;
    let now = now_ms();
    // 宿主重载失败（例如新增了方法导致 obsolete methods）：不刷新、不重定义，直接报错。
    if let Some(error) = &payload.error {
        auto::record_redefined_event(root);
        let mut history = previous.as_ref().map(|s| s.history.clone()).unwrap_or_default();
        push_history(&mut history, &payload.session, &payload.config, &payload.classes, Some(error.clone()), now);
        let request = preserved_auto_request(previous.as_ref());
        let state = State {
            session: payload.session.clone(), config: payload.config.clone(), classes: payload.classes.clone(),
            error: Some(error.clone()), at: now, request, history, not_refreshed: None,
        };
        save_state(root, &state)?;
        let hint = match auto::reload_failed(root, error) {
            Ok(Some(message)) => message,
            Ok(None) => format!("热更新失败（{error}）；服务未停止，修复后重新编译或手动重启后重试。"),
            Err(e) => {
                host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 记录重定义失败提示异常：{e}"));
                format!("热更新失败（{error}）；服务未停止，修复后重新编译或手动重启后重试。")
            }
        };
        let _ = host::notify_with_actions(
            NotificationLevel::Error,
            "类重定义失败",
            &format!("调试会话 {}：{hint}", session_label(&payload.session)),
            &[NotificationAction::new("重新编译", "compile")],
        );
        return Ok(());
    }
    // 空 classes 是宿主成功但无需重载（没有类变化），不产生刷新请求。
    if payload.classes.is_empty() { return Ok(()); }
    // 同一窗口事件重复投递（多窗口同项目）：短时间内完全相同的成功事件只处理一次。
    if let Some(prev) = &previous {
        if prev.at.abs_diff(now) <= DUPLICATE_WINDOW_MS && prev.session == payload.session && prev.config == payload.config
            && prev.classes == payload.classes && prev.error.is_none()
        {
            return Ok(());
        }
    }
    auto::record_redefined_event(root);
    let probe = probe_agent(p)?;
    let mut history = previous.as_ref().map(|s| s.history.clone()).unwrap_or_default();
    push_history(&mut history, &payload.session, &payload.config, &payload.classes, None, now);
    // 现阶段 SDK 无可靠宿主 session 到 JVM 映射，任何重定义事件都不自动写请求；
    // 即使 status.json 里的 host_session 与事件 session 相同，也只提供手动刷新入口。
    let reason = not_refreshed_reason(&probe);
    let legacy = matches!(&probe, AgentProbe::Running(agent) if !agent.receipts_supported);
    let request = preserved_auto_request(previous.as_ref());
    let not_refreshed = if request.is_some() { None } else { Some(reason.clone()) };
    let state = State {
        session: payload.session.clone(),
        config: payload.config.clone(),
        classes: payload.classes.clone(),
        error: None,
        at: now,
        request,
        history,
        not_refreshed,
    };
    save_state(root, &state)?;
    // 正常 Java 重定义成功只更新状态与记录；实际错误和旧协议才弹警告。
    let needs_warning = legacy
        || matches!(&probe, AgentProbe::Invalid(_))
        || matches!(&probe, AgentProbe::Running(agent) if !agent.mode.eq_ignore_ascii_case("refresh-only"));
    if needs_warning {
        let actions = if legacy {
            vec![NotificationAction::new("使用内置 Agent", "use-builtin-agent")]
        } else {
            vec![NotificationAction::new("刷新 Spring（当前 Agent）", "refresh-spring")]
        };
        let hint = if legacy {
            "请执行「使用内置 Agent」，完全重载插件并重启服务。"
        } else {
            "请执行「刷新 Spring（当前 Agent）」。"
        };
        let _ = host::notify_with_actions(
            NotificationLevel::Warning,
            "类已重定义，Spring 未刷新",
            &format!("仅 JVM 已更新：{} 个类；未自动刷新 Spring（{}）。{hint}", payload.classes.len(), reason),
            &actions,
        );
    }
    Ok(())
}

/// 用户主动向当前单 Agent 发送 Spring 刷新请求。目标 Agent UUID 只取自当前 status.json，
/// 不从宿主 session 推导，也不覆盖正常宿主重载历史。
pub(super) fn refresh_current_agent(p: &Project, root: &str) -> Result<String, Error> {
    let previous = read_state(root)?;
    let probe = probe_agent(p)?;
    let agent = match probe {
        AgentProbe::Running(agent) => agent,
        AgentProbe::Missing => return Err("无 Agent：未检测到运行中的 Echo Agent。请先以 Debug 模式启动服务。".into()),
        AgentProbe::Stopped => return Err("无 Agent：Echo Agent 已停止。请先以 Debug 模式启动服务。".into()),
        AgentProbe::Invalid(e) => return Err(format!("错误：Echo Agent 状态文件无效：{e}").into()),
    };
    if !agent.receipts_supported {
        return Err(format!(
                "Agent 版本过旧：当前 Echo Agent（UUID：{}）为旧版 refresh-only 协议，缺少刷新回执字段。已拒绝发送刷新请求，未修改 echoAgentJar 设置。请使用面板的「使用内置 Agent」，完全重载 Echo Hot Reload 插件并重启服务。",
            agent.session
        ).into());
    }
    if !refresh_mode_supported(&agent.mode) {
        return Err(format!("错误：当前 Echo Agent 为 {} 模式，不支持刷新 Spring。", if agent.mode.is_empty() { "未知" } else { agent.mode.as_str() }).into());
    }
    if agent.session.trim().is_empty() {
        return Err("错误：Echo Agent 状态缺少 UUID".into());
    }
    let now = now_ms();
    let seq = next_seq(previous.as_ref(), now);
    let config = previous.as_ref().and_then(|s| s.config.clone());
    let classes = previous.as_ref().map(|s| s.classes.clone()).unwrap_or_default();
    write_request(p, seq, &agent.session, &config, &classes, "manual")?;
    let request = RequestRecord {
        seq,
        note: "已写入手动刷新请求，等待 Agent 回执".into(),
        target: agent.session.clone(),
        at: now,
        kind: "manual".into(),
        change_seq: None,
        change_at: None,
    };
    let state = match previous {
        Some(mut state) => {
            state.request = Some(request);
            state.not_refreshed = None;
            state
        }
        None => State {
            session: String::new(),
            config: None,
            classes: Vec::new(),
            error: None,
            at: now,
            request: Some(request),
            history: Vec::new(),
            not_refreshed: None,
        },
    };
    save_state(root, &state)?;
    Ok(format!("等待回执：已向当前 Echo Agent（{}）发送 Spring 刷新请求（序号 {}）。", agent.session, seq))
}

/// Debug 非结构性 Mapper XML 编译成功后，向当前项目唯一 refresh-only 且支持回执的 Agent
/// 自动发送刷新请求；只复用 refresh_current_agent 的 target+seq 协议，不把发送视为生效。
pub(super) fn auto_refresh_mapper(p: &Project, root: &str, change_seq: u64) -> Result<AutoMapperResult, Error> {
    let previous = read_state(root)?;
    let probe = probe_agent(p)?;
    let agent = match probe {
        AgentProbe::Running(agent) if !agent.receipts_supported => {
            return Ok(AutoMapperResult {
                message: "Agent 版本过旧，未自动刷新 Mapper XML；请使用内置 Agent 并重启服务后手动重试。".into(),
                requested: false,
            });
        }
        AgentProbe::Running(agent) if !refresh_mode_supported(&agent.mode) => {
            return Ok(AutoMapperResult {
                message: format!(
                    "当前 Echo Agent 模式不支持刷新（mode={}），未自动刷新 Mapper XML；可手动重试。",
                    if agent.mode.is_empty() { "未知" } else { agent.mode.as_str() }
                ),
                requested: false,
            });
        }
        AgentProbe::Running(agent) => agent,
        AgentProbe::Missing => {
            return Ok(AutoMapperResult {
                message: "无 Agent，未自动刷新 Mapper XML；可稍后手动重试。".into(),
                requested: false,
            });
        }
        AgentProbe::Stopped => {
            return Ok(AutoMapperResult {
                message: "无 Agent：Echo Agent 已停止，未自动刷新 Mapper XML；可稍后手动重试。".into(),
                requested: false,
            });
        }
        AgentProbe::Invalid(e) => {
            return Ok(AutoMapperResult {
                message: format!("Echo Agent 状态文件无效：{e}；未自动刷新 Mapper XML。"),
                requested: false,
            });
        }
    };
    if let Some(previous_request) = previous.as_ref().and_then(|s| s.request.as_ref()) {
        if previous_request.kind == AUTO_MAPPER_KIND
            && previous_request.change_seq == Some(change_seq)
            && previous_request.target == agent.session
        {
            return Ok(AutoMapperResult {
                message: "已请求刷新 Mapper XML，等待回执。".into(),
                requested: true,
            });
        }
    }
    let now = now_ms();
    let seq = next_seq(previous.as_ref(), now);
    let config = previous.as_ref().and_then(|s| s.config.clone());
    let classes = previous.as_ref().map(|s| s.classes.clone()).unwrap_or_default();
    write_request(p, seq, &agent.session, &config, &classes, AUTO_MAPPER_KIND)?;
    let request = RequestRecord {
        seq,
        note: "已写入自动 Mapper 刷新请求，等待 Agent 回执".into(),
        target: agent.session.clone(),
        at: now,
        kind: AUTO_MAPPER_KIND.into(),
        change_seq: Some(change_seq),
        change_at: auto::last_change_timestamp(root),
    };
    let state = match previous {
        Some(mut state) => {
            state.request = Some(request);
            state.not_refreshed = None;
            state
        }
        None => State {
            session: String::new(),
            config: None,
            classes: Vec::new(),
            error: None,
            at: now,
            request: Some(request),
            history: Vec::new(),
            not_refreshed: None,
        },
    };
    save_state(root, &state)?;
    Ok(AutoMapperResult {
        message: "已请求刷新 Mapper XML，等待回执。".into(),
        requested: true,
    })
}

fn xml_reloaded_count(message: &str) -> u64 {
    let Some(index) = message.find("MyBatis XML:") else { return 0; };
    let rest = message[index + "MyBatis XML:".len()..].trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(0)
}

fn auto_mapper_waiting(request: &RequestRecord, detail: &str) -> RefreshFeedback {
    let elapsed = now_ms().saturating_sub(request.at);
    if request.at > 0 && elapsed >= AUTO_MAPPER_TIMEOUT_MS {
        RefreshFeedback {
            kind: FeedbackKind::Waiting,
            text: format!("Mapper XML 刷新等待超时（{elapsed}ms）；可手动重试。"),
        }
    } else {
        RefreshFeedback {
            kind: FeedbackKind::Waiting,
            text: format!("等待 Mapper XML 刷新回执：{detail}；可手动重试。"),
        }
    }
}

/// 只有 target+seq 匹配且 Agent 回执时间晚于变更时间时，才给出变更到回执的总耗时。
fn matching_receipt_total_ms(agent: &AgentStatus, request: &RequestRecord) -> Option<u64> {
    if agent.request_target != request.target || agent.request_seq != request.seq { return None; }
    let change_at = request.change_at?;
    (agent.updated_at >= change_at && agent.updated_at > 0).then_some(agent.updated_at - change_at)
}

/// 供状态栏/面板展示当前编译序号对应的实际生效状态；旧序号或旧回执不返回结果，避免误报。
pub(super) fn auto_effect_for_change(root: &str, change_seq: u64) -> Option<(String, Option<u64>)> {
    let state = read_state(root).ok()??;
    let request = state.request.as_ref()?;
    if request.kind != AUTO_MAPPER_KIND || request.change_seq != Some(change_seq) {
        return None;
    }
    let p = project_for_root(root)?;
    let feedback = feedback(&p, Some(&state)).ok()?;
    let label = match feedback.kind {
        FeedbackKind::Refreshed => "已生效",
        FeedbackKind::Waiting => "待生效（等待回执）",
        FeedbackKind::Skipped => "未生效（Mapper 未重载）",
        FeedbackKind::Error => "未生效（刷新失败）",
        FeedbackKind::RestartRequired => "未生效（需手动重启）",
        FeedbackKind::NoAgent => "未生效（无 Agent）",
        FeedbackKind::Legacy => "未生效（Agent 版本过旧）",
        FeedbackKind::JvmOnly | FeedbackKind::Idle => return None,
    };
    let total = match probe_agent(&p).ok()? {
        AgentProbe::Running(agent) => matching_receipt_total_ms(&agent, request),
        _ => None,
    };
    Some((label.to_owned(), total))
}

/// 内置 Echo 引擎（reload 模式）的 Java 类重载回执：只有 state=reloaded、无待处理失败/重启，
/// 且回执时间晚于本次变更/编译时间，才视为本次匹配生效；无法可靠关联时返回 None（仅显示编译结果）。
pub(super) fn echo_java_effect_for_change(
    root: &str,
    change_seq: u64,
    change_at: Option<u64>,
    compile_at: Option<u64>,
) -> Option<(String, Option<u64>)> {
    if change_seq == 0 { return None; }
    let c = load(root).ok().flatten()?;
    if c.engine != "echo" { return None; }
    let change_at = change_at?;
    let threshold = compile_at.map_or(change_at, |at| at.max(change_at));
    let p = project_for_root(root)?;
    let agent = match probe_agent(&p).ok()? {
        AgentProbe::Running(agent) => agent,
        _ => return None,
    };
    if !agent.mode.eq_ignore_ascii_case("reload") { return None; }
    if agent.state != "reloaded" || agent.pending_failures > 0 || agent.pending_restart { return None; }
    let receipt_at = if agent.last_reload_at > 0 { agent.last_reload_at } else { agent.updated_at };
    if receipt_at == 0 || receipt_at < threshold { return None; }
    let total = receipt_at.checked_sub(change_at)?;
    Some(("已生效".into(), Some(total)))
}

fn auto_mapper_feedback(probe: &AgentProbe, request: &RequestRecord) -> RefreshFeedback {
    let retry = "可手动重试。";
    let agent = match probe {
        AgentProbe::Missing => return RefreshFeedback {
            kind: FeedbackKind::NoAgent,
            text: format!("无 Agent：未自动刷新 Mapper XML；{retry}"),
        },
        AgentProbe::Stopped => return RefreshFeedback {
            kind: FeedbackKind::NoAgent,
            text: format!("无 Agent：Echo Agent 已停止，未自动刷新 Mapper XML；{retry}"),
        },
        AgentProbe::Invalid(e) => return RefreshFeedback {
            kind: FeedbackKind::Error,
            text: format!("错误：Echo Agent 状态文件无效：{e}；未自动刷新 Mapper XML。"),
        },
        AgentProbe::Running(agent) => agent,
    };
    if !agent.receipts_supported {
        return RefreshFeedback {
            kind: FeedbackKind::Legacy,
            text: "Agent 版本过旧：未自动刷新 Mapper XML；请使用内置 Agent 并重启服务后手动重试。".into(),
        };
    }
    if !refresh_mode_supported(&agent.mode) {
        return RefreshFeedback {
            kind: FeedbackKind::Error,
            text: format!(
                "错误：当前 Echo Agent 模式不支持刷新（mode={}）；Mapper XML 未自动刷新；{retry}",
                if agent.mode.is_empty() { "未知" } else { agent.mode.as_str() }
            ),
        };
    }
    if agent.session != request.target {
        return RefreshFeedback {
            kind: FeedbackKind::NoAgent,
            text: format!("无 Agent：目标 Agent 已不在运行（当前 {}）；Mapper XML 未自动刷新；{retry}", agent.session),
        };
    }
    if agent.request_target == request.target && agent.request_seq == request.seq {
        return match agent.state.as_str() {
            "refreshed" if xml_reloaded_count(&agent.message) > 0 => {
                let timing = matching_receipt_total_ms(agent, request)
                    .map(|ms| format!("（变更到回执总耗时 {ms}ms）"))
                    .unwrap_or_default();
                RefreshFeedback {
                    kind: FeedbackKind::Refreshed,
                    text: format!("Mapper XML 已重载{timing}：{}", agent.message),
                }
            }
            "restart_required" => RefreshFeedback {
                kind: FeedbackKind::RestartRequired,
                text: format!("需要重启服务（请手动重启，不自动停服）：{}", agent.message),
            },
            "refresh_failed" | "error" => RefreshFeedback {
                kind: FeedbackKind::Error,
                text: format!("Mapper XML 刷新失败：{}；{retry}", agent.message),
            },
            "refreshed" | "refresh_skipped" => RefreshFeedback {
                kind: FeedbackKind::Skipped,
                text: format!("Mapper XML 未重载（跳过）：{}；{retry}", agent.message),
            },
            other => auto_mapper_waiting(
                request,
                &format!("Agent 状态为 {}，尚未给出最终结果", if other.is_empty() { "未知" } else { other }),
            ),
        };
    }
    auto_mapper_waiting(request, "当前回执不匹配，旧结果已忽略")
}

fn feedback(p: &Project, state: Option<&State>) -> Result<RefreshFeedback, Error> {
    let probe = probe_agent(p)?;
    let Some(state) = state else {
        return Ok(match probe {
            AgentProbe::Missing => RefreshFeedback { kind: FeedbackKind::NoAgent, text: "无 Agent：未检测到运行中的 Echo Agent。".into() },
            AgentProbe::Stopped => RefreshFeedback { kind: FeedbackKind::NoAgent, text: "无 Agent：Echo Agent 已停止。".into() },
            AgentProbe::Invalid(e) => RefreshFeedback { kind: FeedbackKind::Error, text: format!("错误：Echo Agent 状态文件无效：{e}。") },
            AgentProbe::Running(agent) if !agent.receipts_supported => legacy_feedback(None, &agent),
            AgentProbe::Running(_) => RefreshFeedback { kind: FeedbackKind::Idle, text: "尚无刷新请求".into() },
        });
    };
    let Some(request) = state.request.as_ref() else {
        // 新 status.json 显示 Agent 已恢复运行时，不再让历史停止原因覆盖当前状态。
        if let AgentProbe::Running(agent) = &probe {
            if !agent.receipts_supported {
                return Ok(legacy_feedback(None, agent));
            }
            if let Some(reason) = state.not_refreshed.as_deref()
                && (reason.starts_with("无 Agent") || reason.starts_with("错误"))
            {
                return Ok(RefreshFeedback {
                    kind: FeedbackKind::JvmOnly,
                    text: "仅 JVM 已更新：当前 Echo Agent 已运行，新的 status.json 优先于历史停止原因；请执行命令「刷新 Spring（当前 Agent）」。".into(),
                });
            }
        }
        if let Some(reason) = state.not_refreshed.as_deref() {
            let kind = if reason.starts_with("无 Agent") {
                FeedbackKind::NoAgent
            } else if reason.starts_with("错误") {
                FeedbackKind::Error
            } else if reason.contains("Agent 版本过旧") {
                FeedbackKind::Legacy
            } else {
                FeedbackKind::JvmOnly
            };
            if kind == FeedbackKind::Legacy {
                return Ok(RefreshFeedback { kind, text: "Agent 版本过旧".into() });
            }
            return Ok(RefreshFeedback {
                kind,
                text: format!("仅 JVM 已更新：未自动刷新 Spring（{reason}）。请执行命令「刷新 Spring（当前 Agent）」。"),
            });
        }
        return Ok(match probe {
            AgentProbe::Missing => RefreshFeedback { kind: FeedbackKind::NoAgent, text: "无 Agent：未检测到运行中的 Echo Agent。".into() },
            AgentProbe::Stopped => RefreshFeedback { kind: FeedbackKind::NoAgent, text: "无 Agent：Echo Agent 已停止。".into() },
            AgentProbe::Invalid(e) => RefreshFeedback { kind: FeedbackKind::Error, text: format!("错误：Echo Agent 状态文件无效：{e}。") },
            AgentProbe::Running(agent) if !agent.receipts_supported => legacy_feedback(None, &agent),
            AgentProbe::Running(_) => RefreshFeedback { kind: FeedbackKind::Idle, text: "尚无刷新请求".into() },
        });
    };
    if request.target.trim().is_empty() || request.seq == 0 {
        return Ok(RefreshFeedback {
            kind: FeedbackKind::Error,
            text: "旧格式刷新请求缺少目标 Agent UUID 或有效序号，已忽略；不会显示旧结果。".into(),
        });
    }
    if request.kind == AUTO_MAPPER_KIND {
        return Ok(auto_mapper_feedback(&probe, request));
    }
    let agent = match probe {
        AgentProbe::Missing => return Ok(RefreshFeedback {
            kind: FeedbackKind::NoAgent,
            text: format!("无 Agent：未检测到运行中的 Echo Agent（目标 {}，序号 {}）。", request.target, request.seq),
        }),
        AgentProbe::Stopped => return Ok(RefreshFeedback {
            kind: FeedbackKind::NoAgent,
            text: format!("无 Agent：Echo Agent 已停止（目标 {}，序号 {}）。", request.target, request.seq),
        }),
        AgentProbe::Invalid(e) => return Ok(RefreshFeedback {
            kind: FeedbackKind::Error,
            text: format!("错误：Echo Agent 状态文件无效：{e}（目标 {}，序号 {}）。", request.target, request.seq),
        }),
        AgentProbe::Running(agent) => agent,
    };
    if !agent.receipts_supported {
        return Ok(legacy_feedback(Some(request), &agent));
    }
    if !refresh_mode_supported(&agent.mode) {
        return Ok(RefreshFeedback {
            kind: FeedbackKind::Error,
            text: format!("错误：当前 Echo Agent 模式不支持刷新（mode={}，目标 {}，序号 {}）。",
                if agent.mode.is_empty() { "未知" } else { agent.mode.as_str() }, request.target, request.seq),
        });
    }
    if agent.session != request.target {
        return Ok(RefreshFeedback {
            kind: FeedbackKind::NoAgent,
            text: format!("无 Agent：目标 Agent {} 已不在运行（当前 {}）；序号 {} 的旧回执已忽略。", request.target, agent.session, request.seq),
        });
    }
    if agent.request_target == request.target && agent.request_seq == request.seq {
        return Ok(match agent.state.as_str() {
            "refreshed" => RefreshFeedback {
                kind: FeedbackKind::Refreshed,
                text: format!("Spring 已刷新（Agent {}，序号 {}）：{}", request.target, request.seq, agent.message),
            },
            "refresh_skipped" => RefreshFeedback {
                kind: FeedbackKind::Skipped,
                text: format!("Spring 无需刷新（Agent {}，序号 {}）：{}", request.target, request.seq, agent.message),
            },
            "refresh_failed" => RefreshFeedback {
                kind: FeedbackKind::Error,
                text: format!("Spring 刷新失败（Agent {}，序号 {}）：{}", request.target, request.seq, agent.message),
            },
            "restart_required" => RefreshFeedback {
                kind: FeedbackKind::RestartRequired,
                text: format!("需要重启服务（请手动重启，不自动停服；Agent {}，序号 {}）：{}", request.target, request.seq, agent.message),
            },
            other => RefreshFeedback {
                kind: FeedbackKind::Waiting,
                text: format!("等待 Agent 刷新回执（Agent {}，序号 {}）：Agent 状态为 {}，尚未给出最终结果。", request.target, request.seq, if other.is_empty() { "未知" } else { other }),
            },
        });
    }
    Ok(RefreshFeedback {
        kind: FeedbackKind::Waiting,
        text: format!(
            "等待 Agent 刷新回执（目标 Agent {}，序号 {}）；当前回执 UUID={} 序号={} 不匹配，旧结果已忽略。",
            request.target,
            request.seq,
            if agent.request_target.is_empty() { "（无）" } else { agent.request_target.as_str() },
            agent.request_seq,
        ),
    })
}

fn feedback_for_root(root: &str) -> Result<RefreshFeedback, Error> {
    let state = read_state(root)?;
    let Some(p) = project_for_root(root) else {
        return Ok(RefreshFeedback { kind: FeedbackKind::Idle, text: "尚无刷新请求".into() });
    };
    feedback(&p, state.as_ref())
}

/// 供控制台展示的刷新反馈文本；无项目时返回空。
pub(super) fn refresh_note(root: &str) -> String {
    match feedback_for_root(root) {
        Ok(feedback) if feedback.kind != FeedbackKind::Idle => feedback.labeled(),
        _ => String::new(),
    }
}

/// 读取最近重载记录（新→旧）。旧版本只保存了单条 State 时用当前这条补成一条历史，避免升级后显示为空。
pub(super) fn recent(root: &str) -> Result<Vec<Record>, Error> {
    let Some(state) = read_state(root)? else { return Ok(Vec::new()); };
    let mut list: Vec<Record> = state.history.iter().rev().map(|h| Record {
        session: h.session.clone(),
        config: h.config.clone(),
        classes: h.classes.len(),
        error: h.error.clone(),
        at: h.at,
    }).collect();
    if list.is_empty() && (!state.session.trim().is_empty() || !state.classes.is_empty() || state.error.is_some()) {
        list.push(Record {
            session: state.session,
            config: state.config,
            classes: state.classes.len(),
            error: state.error,
            at: state.at,
        });
    }
    Ok(list)
}

/// 「查看重载记录」：展示最近一次宿主重定义事件、发给 Agent 的请求，以及同 UUID+seq 的刷新回执。
pub(super) fn status(p: &Project, root: &str) -> Result<String, Error> {
    let state = read_state(root)?;
    let probe = probe_agent(p)?;
    let legacy_detail = match &probe {
        AgentProbe::Running(agent) if !agent.receipts_supported => {
            let raw = if agent.message.is_empty() {
                format!("state={}", if agent.state.is_empty() { "未知" } else { agent.state.as_str() })
            } else {
                agent.message.clone()
            };
            Some(format!("Agent 版本过旧详情：UUID：{}；原始错误：{}", agent.session, raw))
        }
        _ => None,
    };
    let host_line = match &state {
        Some(s) => {
            let at = auto::compile_time_text(Some(s.at));
            let config = s.config.as_deref().unwrap_or("attach（无运行配置）");
            let request_line = match (&s.request, &s.not_refreshed) {
                (Some(r), _) => format!(
                    "刷新请求：{}（序号 {}，目标 Agent {}）",
                    r.note, r.seq, if r.target.trim().is_empty() { "（旧格式缺失）" } else { r.target.as_str() },
                ),
                (None, Some(reason)) => format!("自动刷新：未发送（{}）", effective_not_refreshed(reason, &probe)),
                (None, None) => "刷新请求：未发送".into(),
            };
            let host_line = match &s.error {
                Some(error) => {
                    let request = if s.request.as_ref().is_some_and(|r| r.kind == AUTO_MAPPER_KIND) {
                        request_line.clone()
                    } else {
                        "未请求 Spring 刷新。".into()
                    };
                    format!("最近宿主重定义：失败\n会话：{}\n运行配置：{config}\n时间:{at}\n错误：{error}\n{request}", session_label(&s.session))
                }
                None => {
                    format!("最近宿主重定义：成功\n会话：{}\n运行配置：{config}\n时间：{at}\n类（{}）：{}\n{request_line}",
                        session_label(&s.session), s.classes.len(), s.classes.join(", "))
                }
            };
            let history_line = if s.history.is_empty() { String::new() } else {
                let rows = s.history.iter().rev().enumerate().map(|(i, h)| {
                    let result = match &h.error {
                        Some(error) => format!("失败：{error}"),
                        None => format!("成功：{} 个类", h.classes.len()),
                    };
                    format!("{}. {} · 会话 {} · {result}", i + 1, auto::compile_time_text(Some(h.at)), session_label(&h.session))
                }).collect::<Vec<_>>().join("\n");
                format!("\n\n最近重载记录（新→旧）：\n{rows}")
            };
            format!("{host_line}{history_line}")
        }
        None => "尚未收到宿主类重定义事件。请用 OpenIDEA 调试模式启动服务，再执行 Reload Changed Classes 或编译后自动重载。".into(),
    };
    let feedback_line = feedback(p, state.as_ref())?.labeled();
    let detail_line = legacy_detail.map(|line| format!("\n{line}")).unwrap_or_default();
    let plugin_timing = auto::timing_text(root);
    let plugin_timing_line = if plugin_timing.is_empty() { String::new() } else { format!("\n分段时间：{plugin_timing}") };
    let agent_timing = match &probe {
        AgentProbe::Running(agent) if agent.refresh_ms > 0 || agent.spring_ms > 0 || agent.xml_ms > 0 =>
            format!("\nAgent 刷新耗时：总 {}ms（Spring {}ms，MyBatis XML {}ms）", agent.refresh_ms, agent.spring_ms, agent.xml_ms),
        _ => String::new(),
    };
    Ok(format!(
        "引擎：debug（宿主 java-debug 负责类重定义，插件不重复重定义）\n{host_line}\n刷新反馈：{feedback_line}{detail_line}{plugin_timing_line}{agent_timing}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn debug_project() -> (MockHost, Config) {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events"]);
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        (mock, c)
    }

    fn event(data: &str) -> Event {
        Event::Other { kind: "java-classes-redefined".into(), data: data.into() }
    }

    fn write_status(p: &Project, session: &str, mode: &str, state: &str, host_session: Option<&str>, request_target: &str, request_seq: u64, message: &str) {
        let mut value = serde_json::json!({
            "engine": "echo",
            "mode": mode,
            "session": session,
            "pid": "1234",
            "state": state,
            "updated_at": 1_700_000_000_000u64,
            "last_reload_at": 0,
            "reload_count": 0,
            "pending_failures": 0,
            "pending_restart": false,
            "failures": {},
            "class": "spring",
            "message": message,
            "request_target": request_target,
            "request_seq": request_seq,
        });
        if let Some(host_session) = host_session {
            value["host_session"] = serde_json::json!(host_session);
        }
        p.write_file(AGENT_STATUS, &serde_json::to_string(&value).unwrap()).unwrap();
    }

    #[test]
    fn running_agent_pid_reads_only_running_pid() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        p.write_file(AGENT_STATUS, r#"{"session":"s1","pid":"18632","state":"ready","request_target":"s1","request_seq":0}"#).unwrap();
        assert_eq!(running_agent_pid("/project").as_deref(), Some("18632"));
        p.write_file(AGENT_STATUS, r#"{"session":"s1","pid":"18632","state":"stopped"}"#).unwrap();
        assert_eq!(running_agent_pid("/project"), None);
        p.write_file(AGENT_STATUS, r#"{"session":"s1","state":"ready"}"#).unwrap();
        assert_eq!(running_agent_pid("/project"), None);
    }

    #[test]
    fn payload_contract_matches_host_shape() {
        let p: Payload = serde_json::from_str(r#"{"session":"dbg-1","config":"app","classes":["com.a.Foo","com.a.Bar"],"error":null}"#).unwrap();
        let p = normalize(&p);
        assert_eq!(p.session, "dbg-1");
        assert_eq!(p.config.as_deref(), Some("app"));
        assert_eq!(p.classes, vec!["com.a.Bar", "com.a.Foo"]);
        assert_eq!(p.error, None);
        let attached: Payload = serde_json::from_str(r#"{"session":"dbg-2","config":null,"classes":[],"error":"obsolete methods"}"#).unwrap();
        let attached = normalize(&attached);
        assert_eq!(attached.config, None);
        assert_eq!(attached.error.as_deref(), Some("obsolete methods"));
    }

    #[test]
    fn unreliable_binding_only_updates_jvm_and_never_equates_host_session_to_agent_uuid() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", None, "", 0, "ready");
        events(&[event(r#"{"session":"agent-uuid-1","config":"app","classes":["com.a.Foo"],"error":null}"#)], &mock.invocation());
        assert!(!p.exists(REFRESH_REQUEST).unwrap(), "host session must not be guessed as Agent UUID");
        let state = read_state("/project").unwrap().unwrap();
        assert!(state.request.is_none());
        assert!(state.not_refreshed.as_deref().unwrap().contains("SDK 暂无可靠宿主 session 到 JVM 映射"));
        assert!(mock.notifications().is_empty(), "正常 Java 成功事件只更新状态，不弹提示: {:?}", mock.notifications());
        let feedback = feedback(&p, Some(&state)).unwrap();
        assert_eq!(feedback.kind, FeedbackKind::JvmOnly);
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("[仅 JVM 已更新]") && text.contains("仅 JVM 已更新"));
    }

    #[test]
    fn same_host_session_event_never_auto_writes_request_and_manual_refresh_keeps_uuid_seq_feedback() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", Some("dbg-1"), "", 0, "ready");
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":["com.a.Bar","com.a.Foo"],"error":null}"#)], &mock.invocation());
        assert!(!p.exists(REFRESH_REQUEST).unwrap(), "host_session match must not authorize automatic refresh");
        let after_event = read_state("/project").unwrap().unwrap();
        assert!(after_event.request.is_none());
        assert_eq!(after_event.classes, vec!["com.a.Bar", "com.a.Foo"]);
        assert!(after_event.not_refreshed.as_deref().unwrap().contains("手动执行"));
        assert_eq!(feedback(&p, Some(&after_event)).unwrap().kind, FeedbackKind::JvmOnly);
        assert!(mock.notifications().is_empty(), "正常 Java 成功事件不弹警告: {:?}", mock.notifications());

        // 手动刷新只取当前 status.json 的 Agent UUID，并分配唯一 seq。
        let message = refresh_current_agent(&p, "/project").unwrap();
        assert!(message.contains("等待回执") && message.contains("agent-uuid-1"), "{message}");
        let value: serde_json::Value = serde_json::from_str(&p.read_file(REFRESH_REQUEST).unwrap()).unwrap();
        assert_eq!(value["target"], "agent-uuid-1");
        assert_eq!(value["config"], "app");
        assert_eq!(value["classes"], serde_json::json!(["com.a.Bar", "com.a.Foo"]));
        assert_eq!(value["error"], serde_json::Value::Null);
        assert_eq!(value["kind"], "manual");
        assert!(value.get("session").is_none());
        let seq = value["seq"].as_u64().unwrap();
        assert!(seq > 0);
        let state = read_state("/project").unwrap().unwrap();
        let request = state.request.clone().unwrap();
        assert_eq!(request.target, "agent-uuid-1");
        assert_eq!(request.seq, seq);
        assert_eq!(feedback(&p, Some(&state)).unwrap().kind, FeedbackKind::Waiting);
        // 旧回执（不同 seq）不能显示为当前刷新成功。
        write_status(&p, "agent-uuid-1", "refresh-only", "refreshed", Some("dbg-1"), "agent-uuid-1", seq - 1, "old success");
        let stale = feedback(&p, Some(&state)).unwrap();
        assert_eq!(stale.kind, FeedbackKind::Waiting);
        assert!(stale.text.contains("旧结果已忽略"));
        // 同 UUID + 同 seq 的正常回执才显示刷新结果。
        write_status(&p, "agent-uuid-1", "refresh-only", "refreshed", Some("dbg-1"), "agent-uuid-1", seq, "1 refreshed");
        let fresh = feedback(&p, Some(&state)).unwrap();
        assert_eq!(fresh.kind, FeedbackKind::Refreshed);
        assert!(fresh.text.contains("Spring 已刷新") && fresh.text.contains("1 refreshed"));
        assert!(status(&p, "/project").unwrap().contains("Spring 已刷新"));
        // 同 UUID+seq 的错误回执显示错误；无需刷新显示跳过。
        write_status(&p, "agent-uuid-1", "refresh-only", "refresh_failed", Some("dbg-1"), "agent-uuid-1", seq, "boom");
        let failed = feedback(&p, Some(&state)).unwrap();
        assert_eq!(failed.kind, FeedbackKind::Error);
        assert!(failed.text.contains("Spring 刷新失败") && failed.text.contains("boom"));
        let note = refresh_note("/project");
        assert!(note.contains("Spring 刷新失败") && note.contains("boom") && note.starts_with("[错误]"), "{note}");
        write_status(&p, "agent-uuid-1", "refresh-only", "refresh_skipped", Some("dbg-1"), "agent-uuid-1", seq, "no beans");
        assert_eq!(feedback(&p, Some(&state)).unwrap().kind, FeedbackKind::Skipped);
        // jar 内 XML / 复杂映射无法热重载时回执要求重启，面板明确提示而不是静默跳过或显示已刷新。
        write_status(&p, "agent-uuid-1", "refresh-only", "restart_required", Some("dbg-1"), "agent-uuid-1", seq,
            "MyBatis XML: 0 reloaded, 0 failed, 1 restart required (jar mapper)");
        let restart = feedback(&p, Some(&state)).unwrap();
        assert_eq!(restart.kind, FeedbackKind::RestartRequired);
        assert!(restart.text.contains("需要重启服务") && restart.text.contains("1 restart required"), "{}", restart.text);
        assert!(restart.text.contains("请手动重启") && restart.text.contains("不自动停服"), "{}", restart.text);
        let restart_note = refresh_note("/project");
        assert!(restart_note.starts_with("[需要重启服务]") && restart_note.contains("MyBatis XML"), "{restart_note}");

        // 手动刷新后同 session 的新事件仍不自动写请求；事件只记录 JVM 已更新，不改写请求文件。
        let manual_request = p.read_file(REFRESH_REQUEST).unwrap();
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":["com.a.Baz"],"error":null}"#)], &mock.invocation());
        assert_eq!(p.read_file(REFRESH_REQUEST).unwrap(), manual_request);
        let after_second = read_state("/project").unwrap().unwrap();
        assert!(after_second.request.is_none(), "事件不得生成自动请求");
        assert!(after_second.not_refreshed.is_some());
        assert_eq!(after_second.classes, vec!["com.a.Baz"]);
    }

    #[test]
    fn wrong_target_or_replaced_agent_never_shows_success_and_manual_reports_no_agent_and_error() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        // 无 Agent。
        let err = refresh_current_agent(&p, "/project").unwrap_err().to_string();
        assert!(err.contains("无 Agent"), "{err}");
        assert_eq!(feedback(&p, read_state("/project").unwrap().as_ref()).unwrap().kind, FeedbackKind::NoAgent);
        // 状态文件错误。
        p.write_file(AGENT_STATUS, "{not json").unwrap();
        let err = refresh_current_agent(&p, "/project").unwrap_err().to_string();
        assert!(err.contains("错误"), "{err}");
        assert_eq!(feedback(&p, read_state("/project").unwrap().as_ref()).unwrap().kind, FeedbackKind::Error);
        // 正常 Agent：手动请求目标必须是当前 UUID。
        write_status(&p, "agent-uuid-2", "refresh-only", "ready", None, "", 0, "ready");
        let message = refresh_current_agent(&p, "/project").unwrap();
        assert!(message.contains("等待回执") && message.contains("agent-uuid-2"));
        let state = read_state("/project").unwrap().unwrap();
        let request = state.request.clone().unwrap();
        assert_eq!(request.target, "agent-uuid-2");
        assert_eq!(request.kind, "manual");
        let value: serde_json::Value = serde_json::from_str(&p.read_file(REFRESH_REQUEST).unwrap()).unwrap();
        assert_eq!(value["target"], "agent-uuid-2");
        assert_eq!(value["seq"].as_u64().unwrap(), request.seq);
        // Agent 已更换 UUID：旧目标没有运行中的 Agent，不能显示为成功。
        write_status(&p, "agent-uuid-3", "refresh-only", "refreshed", None, "agent-uuid-3", request.seq, "maybe new");
        let replaced = feedback(&p, Some(&state)).unwrap();
        assert_eq!(replaced.kind, FeedbackKind::NoAgent);
        assert!(replaced.text.contains("已不在运行") && replaced.text.contains("旧回执已忽略"));
        // 同一 Agent 但回执 UUID 不匹配：仍在等待，不误报。
        write_status(&p, "agent-uuid-2", "refresh-only", "refreshed", None, "other-uuid", request.seq, "wrong");
        assert_eq!(feedback(&p, Some(&state)).unwrap().kind, FeedbackKind::Waiting);
        // 手动请求不覆盖已有宿主重载历史。
        assert!(read_state("/project").unwrap().unwrap().history.is_empty());
    }

    #[test]
    fn old_stored_request_without_target_is_ignored() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "refreshed", None, "", 0, "old result");
        let legacy = serde_json::json!({
            "session": "dbg-1", "config": "app", "classes": ["com.a.Foo"], "error": null,
            "at": 1,
            "request": { "seq": 7, "note": "已写入刷新请求" },
            "history": []
        });
        host::storage::set(&state_key("/project"), &legacy.to_string()).unwrap();
        let state = read_state("/project").unwrap().unwrap();
        let feedback = feedback(&p, Some(&state)).unwrap();
        assert_eq!(feedback.kind, FeedbackKind::Error);
        assert!(feedback.text.contains("旧格式") && feedback.text.contains("不会显示旧结果"));
        let text = status(&p, "/project").unwrap();
        assert!(!text.contains("Spring 已刷新"), "{text}");
    }

    #[test]
    fn failure_empty_and_other_engines_do_not_request_refresh() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":[],"error":"must support redefineClasses"}"#)], &mock.invocation());
        assert!(!p.exists(REFRESH_REQUEST).unwrap());
        assert!(mock.notifications().iter().any(|n| n.level == NotificationLevel::Error && n.body.contains("must support redefineClasses")));
        assert!(read_state("/project").unwrap().unwrap().error.is_some());
        assert_eq!(recent("/project").unwrap()[0].error.as_deref(), Some("must support redefineClasses"));
        // 空 classes 成功事件：什么都不做。
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":[],"error":null}"#)], &mock.invocation());
        assert_eq!(read_state("/project").unwrap().unwrap().error.as_deref(), Some("must support redefineClasses"));
        // 非 debug 引擎（默认 echo）：完全忽略，不写请求文件。
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":["com.a.Foo"],"error":null}"#)], &mock.invocation());
        assert!(!p.exists(REFRESH_REQUEST).unwrap());
    }

    #[test]
    fn sequence_is_unique_across_requests_and_duplicate_event_delivery_is_ignored() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", Some("dbg-1"), "", 0, "ready");
        let first = r#"{"session":"dbg-1","config":"app","classes":["com.a.Foo"],"error":null}"#;
        events(&[event(first)], &mock.invocation());
        assert!(!p.exists(REFRESH_REQUEST).unwrap());
        assert!(read_state("/project").unwrap().unwrap().request.is_none());
        let history_len = read_state("/project").unwrap().unwrap().history.len();
        events(&[event(first)], &mock.invocation());
        assert_eq!(read_state("/project").unwrap().unwrap().history.len(), history_len, "同一事件重复投递不应重复记录");
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", Some("dbg-2"), "", 0, "ready");
        events(&[event(r#"{"session":"dbg-2","config":"app","classes":["com.a.Foo"],"error":null}"#)], &mock.invocation());
        assert!(!p.exists(REFRESH_REQUEST).unwrap());
        refresh_current_agent(&p, "/project").unwrap();
        let seq1 = read_state("/project").unwrap().unwrap().request.unwrap().seq;
        refresh_current_agent(&p, "/project").unwrap();
        let seq2 = read_state("/project").unwrap().unwrap().request.unwrap().seq;
        assert!(seq2 > seq1);
        let value: serde_json::Value = serde_json::from_str(&p.read_file(REFRESH_REQUEST).unwrap()).unwrap();
        assert_eq!(value["target"], "agent-uuid-1");
        assert_eq!(value["seq"].as_u64().unwrap(), seq2);
        assert_eq!(value["kind"], "manual");
    }

    #[test]
    fn status_reports_last_event_without_agent_file() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        assert!(status(&p, "/project").unwrap().contains("尚未收到宿主类重定义事件"));
        events(&[event(r#"{"session":"dbg-9","config":null,"classes":["com.a.Foo"],"error":null}"#)], &mock.invocation());
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("dbg-9") && text.contains("attach") && text.contains("com.a.Foo"));
        assert!(text.contains("[无 Agent]"));
    }

    #[test]
    fn history_keeps_latest_eight_records_newest_first() {
        let (mock, _) = debug_project();
        for i in 0..11 {
            let data = format!(r#"{{"session":"dbg-{i}","config":"app","classes":["com.a.C{i}"],"error":null}}"#);
            events(&[event(&data)], &mock.invocation());
        }
        let list = recent("/project").unwrap();
        assert_eq!(list.len(), 8);
        assert_eq!(list[0].session, "dbg-10");
        assert_eq!(list[0].classes, 1);
        assert_eq!(list[7].session, "dbg-3");
        assert!(status(&mock.invocation().project().unwrap(), "/project").unwrap().contains("最近重载记录"));
    }

    #[test]
    fn agent_presence_marks_failed_agent_states_separately_from_ready() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "reload_failed", None, "", 0, "boom");
        assert_eq!(agent_presence("/project"), AgentPresence::Failed);
        write_status(&p, "agent-uuid-1", "refresh-only", "reloaded", None, "", 0, "Method bodies replaced successfully");
        assert_eq!(agent_presence("/project"), AgentPresence::Reloaded);
        let partial = serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "agent-uuid-1", "pid": "1234",
            "state": "partial_reload", "updated_at": 1_700_000_000_000u64, "last_reload_at": 0, "reload_count": 1,
            "pending_failures": 1, "pending_restart": true, "failures": {"Bad": "Restart required: schema changed"},
            "class": "Good,Bad", "message": "Batch reload", "request_target": "", "request_seq": 0
        });
        p.write_file(AGENT_STATUS, &partial.to_string()).unwrap();
        assert_eq!(agent_presence("/project"), AgentPresence::Partial);
        // 旧版 Agent 写 reloaded 但带未解决失败时也按部分成功处理，避免过期成功状态。
        let stale = serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "agent-uuid-1", "pid": "1234",
            "state": "reloaded", "updated_at": 1_700_000_000_000u64, "last_reload_at": 0, "reload_count": 1,
            "pending_failures": 1, "pending_restart": false, "failures": {"Bad": "boom"},
            "class": "Good", "message": "Method bodies replaced successfully", "request_target": "", "request_seq": 0
        });
        p.write_file(AGENT_STATUS, &stale.to_string()).unwrap();
        assert_eq!(agent_presence("/project"), AgentPresence::Partial);
        write_status(&p, "agent-uuid-1", "refresh-only", "restart_required", None, "", 0, "Restart required: schema changed");
        assert_eq!(agent_presence("/project"), AgentPresence::RestartRequired);
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", None, "", 0, "ready");
        assert_eq!(agent_presence("/project"), AgentPresence::Running);
        write_status(&p, "agent-uuid-1", "refresh-only", "stopped", None, "", 0, "stopped");
        assert_eq!(agent_presence("/project"), AgentPresence::Stopped);
    }

    #[test]
    fn legacy_refresh_only_agent_without_receipt_fields_refuses_request_and_keeps_setting() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        mock.set_setting("echoAgentJar", "\"C:/Old/echo-agent-0.7.0.jar\"");
        // 旧版 refresh-only status.json 没有 request_target / request_seq 回执字段。
        p.write_file(AGENT_STATUS, &serde_json::json!({
            "engine": "echo",
            "mode": "refresh-only",
            "session": "legacy-agent-uuid",
            "pid": "1234",
            "state": "ready",
            "updated_at": 1_700_000_000_000u64,
            "last_reload_at": 0,
            "reload_count": 0,
            "pending_failures": 0,
            "pending_restart": false,
            "failures": {},
            "class": "spring",
            "message": "ready"
        }).to_string()).unwrap();
        let err = refresh_current_agent(&p, "/project").unwrap_err().to_string();
        assert!(err.contains("Agent 版本过旧") && err.contains("legacy-agent-uuid"), "{err}");
        assert!(err.contains("已拒绝发送刷新请求") && err.contains("重启服务"), "{err}");
        assert!(!p.exists(REFRESH_REQUEST).unwrap(), "旧协议禁止发送刷新请求");
        assert_eq!(host::setting_string("echoAgentJar").unwrap(), "C:/Old/echo-agent-0.7.0.jar", "不得修改用户配置");
        let feedback = feedback(&p, None).unwrap();
        assert_eq!(feedback.kind, FeedbackKind::Legacy);
        assert_eq!(feedback.text, "Agent 版本过旧");
        assert_eq!(feedback.labeled(), "[Agent 版本过旧]");
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("Agent 版本过旧"), "{text}");
        assert!(text.contains("UUID：legacy-agent-uuid") && text.contains("原始错误：ready"), "{text}");
        assert_eq!(agent_presence("/project"), AgentPresence::Legacy);
        assert!(!new_agent_effective("/project"));
    }

    #[test]
    fn fresh_running_status_overrides_historical_stopped_reason_and_dedupes_label() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        // 先产生一条历史“无 Agent / 已停止”事件记录。
        write_status(&p, "agent-uuid-1", "refresh-only", "stopped", None, "", 0, "stopped");
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":["com.a.Foo"],"error":null}"#)], &mock.invocation());
        let old = read_state("/project").unwrap().unwrap();
        assert!(old.not_refreshed.as_deref().unwrap().contains("无 Agent"));
        // 新 status.json 显示 Agent 已恢复运行，历史停止原因不能再压过新状态。
        write_status(&p, "agent-uuid-2", "refresh-only", "ready", None, "", 0, "ready");
        let state = read_state("/project").unwrap().unwrap();
        let feedback = feedback(&p, Some(&state)).unwrap();
        assert_eq!(feedback.kind, FeedbackKind::JvmOnly, "{}", feedback.text);
        assert!(feedback.text.contains("新的 status.json 优先于历史停止原因"), "{}", feedback.text);
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("历史停止原因已被新 status.json 取代"), "{text}");
        assert!(!text.contains("Echo Agent 已停止"), "{text}");
        let note = refresh_note("/project");
        assert!(note.contains("[仅 JVM 已更新]") && !note.contains("已停止"), "{note}");
    }

    #[test]
    fn labeled_no_agent_text_does_not_repeat_prefix() {
        let (mock, _) = debug_project();
        let _p = mock.invocation().project().unwrap();
        let feedback = feedback(&mock.invocation().project().unwrap(), None).unwrap();
        assert_eq!(feedback.kind, FeedbackKind::NoAgent);
        let labeled = feedback.labeled();
        assert_eq!(labeled.matches("无 Agent").count(), 1, "{labeled}");
        assert!(labeled.starts_with("[无 Agent] "), "{labeled}");
    }

    #[test]
    fn refresh_only_agent_ready_ignores_old_pending_restart_and_failures() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "restart_required", None, "", 0, "jar mapper");
        p.write_file(AGENT_STATUS, r#"{"engine":"echo","mode":"refresh-only","session":"agent-uuid-1","pid":"1234","state":"restart_required","pending_failures":1,"pending_restart":true,"class":"spring","message":"MyBatis XML: 17 restart required","request_target":"","request_seq":0}"#).unwrap();
        assert!(refresh_only_agent_ready("/project"), "旧 pending_restart 不应把 XML 修改改道为自动重启");
        p.write_file(AGENT_STATUS, r#"{"engine":"echo","mode":"refresh-only","session":"agent-uuid-1","pid":"1234","state":"refresh_failed","pending_failures":1,"pending_restart":false,"class":"spring","message":"boom","request_target":"agent-uuid-1","request_seq":2}"#).unwrap();
        assert!(refresh_only_agent_ready("/project"));
        write_status(&p, "agent-uuid-1", "reload", "ready", None, "", 0, "ready");
        assert!(!refresh_only_agent_ready("/project"));
    }

    #[test]
    fn auto_mapper_request_dedupes_same_compile_and_sends_new_seq_for_later_change() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", None, "", 0, "ready");
        let first = auto_refresh_mapper(&p, "/project", 1).unwrap();
        assert!(first.requested && first.message == "已请求刷新 Mapper XML，等待回执。", "{}", first.message);
        assert!(!first.message.contains("agent-uuid-1") && !first.message.contains("不视为已生效"));
        let value: serde_json::Value = serde_json::from_str(&p.read_file(REFRESH_REQUEST).unwrap()).unwrap();
        assert_eq!(value["target"], "agent-uuid-1");
        assert_eq!(value["kind"], "auto-mapper");
        let seq1 = value["seq"].as_u64().unwrap();
        let raw = p.read_file(REFRESH_REQUEST).unwrap();

        // 同一编译序号重复进入交接不得重复写请求/递增序号。
        let same = auto_refresh_mapper(&p, "/project", 1).unwrap();
        assert!(same.requested);
        assert_eq!(same.message, first.message, "重复请求沿用精简提示");
        assert!(!same.message.contains(&seq1.to_string()));
        assert_eq!(p.read_file(REFRESH_REQUEST).unwrap(), raw, "同一编译序号不得重复写请求");
        let state = read_state("/project").unwrap().unwrap();
        assert_eq!(state.request.as_ref().unwrap().seq, seq1);

        // 新的 XML 变更产生新序号，避免丢失后续变更。
        let next = auto_refresh_mapper(&p, "/project", 2).unwrap();
        assert!(next.requested);
        let value2: serde_json::Value = serde_json::from_str(&p.read_file(REFRESH_REQUEST).unwrap()).unwrap();
        let seq2 = value2["seq"].as_u64().unwrap();
        assert!(seq2 > seq1, "seq {seq2} > {seq1}");
        assert_eq!(value2["target"], "agent-uuid-1");

        // 无 Agent / 旧协议不发送请求，只给出可手动重试的简短提示。
        write_status(&p, "agent-uuid-1", "other-mode", "ready", None, "", 0, "ready");
        let before = p.read_file(REFRESH_REQUEST).unwrap();
        let not_ready = auto_refresh_mapper(&p, "/project", 3).unwrap();
        assert!(!not_ready.requested);
        assert!(not_ready.message.contains("未自动刷新 Mapper XML") && not_ready.message.contains("可手动重试"), "{}", not_ready.message);
        assert_eq!(p.read_file(REFRESH_REQUEST).unwrap(), before);
        p.write_file(AGENT_STATUS, r#"{"engine":"echo","mode":"refresh-only","session":"legacy","pid":"1234","state":"ready"}"#).unwrap();
        let legacy = auto_refresh_mapper(&p, "/project", 4).unwrap();
        assert!(!legacy.requested && legacy.message.contains("Agent 版本过旧") && legacy.message.contains("使用内置 Agent"), "{}", legacy.message);
        assert_eq!(p.read_file(REFRESH_REQUEST).unwrap(), before, "旧协议禁止写刷新请求");
        write_status(&p, "agent-uuid-1", "refresh-only", "stopped", None, "", 0, "stopped");
        let stopped = auto_refresh_mapper(&p, "/project", 5).unwrap();
        assert!(!stopped.requested && stopped.message.contains("Echo Agent 已停止") && stopped.message.contains("未自动刷新 Mapper XML"), "{}", stopped.message);
    }

    #[test]
    fn auto_mapper_feedback_requires_matching_receipt_and_real_xml_reload() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", None, "", 0, "ready");
        let sent = auto_refresh_mapper(&p, "/project", 9).unwrap();
        assert!(sent.requested);
        let seq = read_state("/project").unwrap().unwrap().request.unwrap().seq;
        let current = || read_state("/project").unwrap();

        // 仅 target+seq 匹配且真实 XML reloaded>0 才算成功。
        write_status(&p, "agent-uuid-1", "refresh-only", "refreshed", None, "agent-uuid-1", seq,
            "Spring refresh: 1 refreshed, 0 failed; MyBatis XML: 1 reloaded, 0 failed");
        let ok = feedback(&p, current().as_ref()).unwrap();
        assert_eq!(ok.kind, FeedbackKind::Refreshed);
        assert!(ok.text.contains("Mapper XML 已重载"), "{}", ok.text);
        assert!(!ok.text.contains("agent-uuid-1") && !ok.text.contains(&seq.to_string()), "自动 Mapper 提示精简: {}", ok.text);

        // 旧序号/错 target 回执不算成功。
        write_status(&p, "agent-uuid-1", "refresh-only", "refreshed", None, "agent-uuid-1", seq - 1,
            "MyBatis XML: 1 reloaded, 0 failed");
        assert_eq!(feedback(&p, current().as_ref()).unwrap().kind, FeedbackKind::Waiting);
        write_status(&p, "agent-uuid-1", "refresh-only", "refreshed", None, "other-agent", seq,
            "MyBatis XML: 1 reloaded, 0 failed");
        assert_eq!(feedback(&p, current().as_ref()).unwrap().kind, FeedbackKind::Waiting);

        // 匹配回执但 XML 未真实重载（跳过/失败）只提示可手动重试，不冒充成功。
        write_status(&p, "agent-uuid-1", "refresh-only", "refreshed", None, "agent-uuid-1", seq,
            "Spring refresh: 1 refreshed, 0 failed; MyBatis XML: 0 reloaded, 0 failed, 2 skipped");
        let skipped = feedback(&p, current().as_ref()).unwrap();
        assert_eq!(skipped.kind, FeedbackKind::Skipped);
        assert!(skipped.text.contains("未重载") && skipped.text.contains("可手动重试"), "{}", skipped.text);
        write_status(&p, "agent-uuid-1", "refresh-only", "refresh_skipped", None, "agent-uuid-1", seq,
            "MyBatis XML: 0 reloaded, 0 failed, 1 skipped");
        let skip2 = feedback(&p, current().as_ref()).unwrap();
        assert_eq!(skip2.kind, FeedbackKind::Skipped);
        assert!(skip2.text.contains("可手动重试"), "{}", skip2.text);
        write_status(&p, "agent-uuid-1", "refresh-only", "refresh_failed", None, "agent-uuid-1", seq,
            "MyBatis XML: 0 reloaded, 1 failed");
        let failed = feedback(&p, current().as_ref()).unwrap();
        assert_eq!(failed.kind, FeedbackKind::Error);
        assert!(failed.text.contains("Mapper XML 刷新失败") && failed.text.contains("可手动重试"), "{}", failed.text);
        write_status(&p, "agent-uuid-1", "refresh-only", "restart_required", None, "agent-uuid-1", seq,
            "MyBatis XML: 0 reloaded, 0 failed, 1 restart required");
        let restart = feedback(&p, current().as_ref()).unwrap();
        assert_eq!(restart.kind, FeedbackKind::RestartRequired);
        assert!(restart.text.contains("请手动重启") && restart.text.contains("不自动停服"), "{}", restart.text);

        // 超时、无 Agent、旧协议均简短提示可手动重试。
        let mut timed = read_state("/project").unwrap().unwrap();
        timed.request.as_mut().unwrap().at = now_ms().saturating_sub(AUTO_MAPPER_TIMEOUT_MS + 1_000);
        save_state("/project", &timed).unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", None, "", 0, "ready");
        let timeout = feedback(&p, current().as_ref()).unwrap();
        assert_eq!(timeout.kind, FeedbackKind::Waiting);
        assert!(timeout.text.contains("等待超时") && timeout.text.contains("可手动重试"), "{}", timeout.text);
        write_status(&p, "agent-uuid-1", "refresh-only", "stopped", None, "", 0, "stopped");
        let no_agent = feedback(&p, current().as_ref()).unwrap();
        assert_eq!(no_agent.kind, FeedbackKind::NoAgent);
        assert!(no_agent.text.contains("可手动重试"), "{}", no_agent.text);
        p.write_file(AGENT_STATUS, r#"{"engine":"echo","mode":"refresh-only","session":"legacy","pid":"1234","state":"ready"}"#).unwrap();
        let legacy = feedback(&p, current().as_ref()).unwrap();
        assert_eq!(legacy.kind, FeedbackKind::Legacy);
        assert!(legacy.text.contains("Agent 版本过旧") && legacy.text.contains("手动重试"), "{}", legacy.text);
    }

    #[test]
    fn mixed_java_events_keep_auto_mapper_request_and_show_host_result_before_and_after_receipt() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-uuid-1", "refresh-only", "ready", None, "", 0, "ready");
        let sent = auto_refresh_mapper(&p, "/project", 7).unwrap();
        assert!(sent.requested);
        let raw_request = p.read_file(REFRESH_REQUEST).unwrap();
        let seq = read_state("/project").unwrap().unwrap().request.unwrap().seq;

        // 回执前到达 Java 成功事件：保留自动请求，宿主成功与等待回执同时可查。
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":["com.a.Foo"],"error":null}"#)], &mock.invocation());
        let before = read_state("/project").unwrap().unwrap();
        assert_eq!(before.request.as_ref().unwrap().kind, AUTO_MAPPER_KIND);
        assert_eq!(before.request.as_ref().unwrap().seq, seq);
        assert_eq!(p.read_file(REFRESH_REQUEST).unwrap(), raw_request);
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("最近宿主重定义：成功") && text.contains("com.a.Foo"), "{text}");
        assert!(text.contains("刷新请求：已写入自动 Mapper 刷新请求") && text.contains("等待 Mapper XML 刷新回执"), "{text}");
        assert_eq!(feedback(&p, Some(&before)).unwrap().kind, FeedbackKind::Waiting);

        // 回执后：Mapper 成功与宿主成功分别展示。
        write_status(&p, "agent-uuid-1", "refresh-only", "refreshed", None, "agent-uuid-1", seq,
            "Spring refresh: 1 refreshed, 0 failed; MyBatis XML: 1 reloaded, 0 failed");
        let receipt = read_state("/project").unwrap().unwrap();
        assert_eq!(feedback(&p, Some(&receipt)).unwrap().kind, FeedbackKind::Refreshed);
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("最近宿主重定义：成功") && text.contains("Mapper XML 已重载"), "{text}");

        // 回执后到达新的 Java 成功事件：宿主结果更新，Mapper 回执仍保留。
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":["com.a.Bar"],"error":null}"#)], &mock.invocation());
        let after = read_state("/project").unwrap().unwrap();
        assert_eq!(after.request.as_ref().unwrap().seq, seq);
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("com.a.Bar") && text.contains("Mapper XML 已重载"), "{text}");
        assert_eq!(feedback(&p, Some(&after)).unwrap().kind, FeedbackKind::Refreshed);

        // 回执后到达 Java 失败事件：不吞宿主错误，也不丢掉 Mapper 成功回执。
        events(&[event(r#"{"session":"dbg-2","config":"app","classes":["com.a.Foo"],"error":"obsolete methods"}"#)], &mock.invocation());
        let failed = read_state("/project").unwrap().unwrap();
        assert_eq!(failed.error.as_deref(), Some("obsolete methods"));
        assert_eq!(failed.request.as_ref().unwrap().seq, seq);
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("最近宿主重定义：失败") && text.contains("obsolete methods"), "{text}");
        assert!(text.contains("刷新请求：已写入自动 Mapper 刷新请求") && text.contains("Mapper XML 已重载"), "{text}");
        assert_eq!(feedback(&p, Some(&failed)).unwrap().kind, FeedbackKind::Refreshed);
        assert!(mock.notifications().iter().any(|n| n.title == "类重定义失败" && n.body.contains("obsolete methods")), "{:?}", mock.notifications());

        // 回执前到达 Java 失败事件：保留新自动请求，宿主错误与等待回执同时可查。
        let next = auto_refresh_mapper(&p, "/project", 8).unwrap();
        assert!(next.requested);
        let new_seq = read_state("/project").unwrap().unwrap().request.unwrap().seq;
        assert!(new_seq > seq);
        events(&[event(r#"{"session":"dbg-3","config":"app","classes":["com.a.Baz"],"error":"must support redefineClasses"}"#)], &mock.invocation());
        let failed_before = read_state("/project").unwrap().unwrap();
        assert_eq!(failed_before.request.as_ref().unwrap().seq, new_seq);
        let text = status(&p, "/project").unwrap();
        assert!(text.contains("最近宿主重定义：失败") && text.contains("must support redefineClasses"), "{text}");
        assert!(text.contains("等待 Mapper XML 刷新回执"), "{text}");
        assert_eq!(feedback(&p, Some(&failed_before)).unwrap().kind, FeedbackKind::Waiting);
    }

    #[test]
    fn legacy_protocol_java_event_still_warns_while_new_agent_success_is_silent() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        p.write_file(AGENT_STATUS, r#"{"engine":"echo","mode":"refresh-only","session":"legacy","pid":"1234","state":"ready"}"#).unwrap();
        events(&[event(r#"{"session":"dbg-1","config":"app","classes":["com.a.Foo"],"error":null}"#)], &mock.invocation());
        let warning = mock.notifications_with_actions();
        assert_eq!(warning.len(), 1, "{warning:?}");
        assert_eq!(warning[0].notification.title, "类已重定义，Spring 未刷新");
        assert!(warning[0].notification.body.contains("Agent 版本过旧") && warning[0].notification.body.contains("使用内置 Agent"));
        assert!(warning[0].actions.iter().any(|a| a.command == "use-builtin-agent"));
        assert!(!p.exists(REFRESH_REQUEST).unwrap(), "纯 Java 事件不得写刷新请求");
    }

    #[test]
    fn reload_mode_agent_accepts_mapper_refresh_and_reports_effective_only_with_matching_receipt_and_timing() {
        let (mock, _) = debug_project();
        let p = mock.invocation().project().unwrap();
        write_status(&p, "agent-reload", "reload", "ready", None, "", 0, "ready");
        let sent = auto_refresh_mapper(&p, "/project", 21).unwrap();
        assert!(sent.requested, "{}", sent.message);
        let request = read_state("/project").unwrap().unwrap().request.unwrap();
        assert_eq!(request.target, "agent-reload");
        assert_eq!(request.kind, AUTO_MAPPER_KIND);
        assert!(auto_effect_for_change("/project", 20).is_none(), "旧编译序号不得显示回执");
        assert_eq!(auto_effect_for_change("/project", 21).unwrap().0, "待生效（等待回执）");

        // 旧 seq 回执不生效。
        write_status(&p, "agent-reload", "reload", "refreshed", None, "agent-reload", request.seq - 1,
            "Spring refresh: 1 refreshed, 0 failed; MyBatis XML: 1 reloaded, 0 failed");
        assert_eq!(feedback(&p, read_state("/project").unwrap().as_ref()).unwrap().kind, FeedbackKind::Waiting);
        assert_eq!(auto_effect_for_change("/project", 21).unwrap().0, "待生效（等待回执）");

        // 匹配 target+seq 且 XML 真实重载：给出变更到回执总耗时，且 reload 模式手动刷新也可用。
        let mut state = read_state("/project").unwrap().unwrap();
        state.request.as_mut().unwrap().change_at = Some(1_700_000_000_000u64 - 250);
        save_state("/project", &state).unwrap();
        write_status(&p, "agent-reload", "reload", "refreshed", None, "agent-reload", request.seq,
            "Spring refresh: 1 refreshed, 0 failed; MyBatis XML: 1 reloaded, 0 failed");
        let ok = feedback(&p, read_state("/project").unwrap().as_ref()).unwrap();
        assert_eq!(ok.kind, FeedbackKind::Refreshed);
        assert!(ok.text.contains("变更到回执总耗时 250ms"), "{}", ok.text);
        let effect = auto_effect_for_change("/project", 21).unwrap();
        assert_eq!(effect.0, "已生效");
        assert_eq!(effect.1, Some(250));
        let manual = refresh_current_agent(&p, "/project").unwrap();
        assert!(manual.contains("等待回执") && manual.contains("agent-reload"), "{manual}");
    }
}
