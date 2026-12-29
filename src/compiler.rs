//! 常驻增量 javac：按项目隔离一个由项目独立 JDK 启动的 EchoCompiler 进程，
//! 通过宿主 `process:java` 的 Child 句柄走 stdin/stdout 行协议，不开放网络或监听项目指令文件。
//! 请求/结果带序号匹配，stdout 分块由行缓冲拼接；不可用或进程退出时明确回退原后台 javac。
use super::*;
use std::cell::RefCell;
use std::collections::BTreeMap;

const POLL_MS: u32 = 250;
const REQUEST_TIMEOUT_MS: u64 = 180_000;
const IDLE_RELEASE_MS: u64 = 300_000;
/// 宿主同时最多保留 8 个子进程句柄；预留余量给其他功能。
const MAX_SESSION_PROCESSES: usize = 6;
const READY_PREFIX: &str = "@@ECHO-JAVAC-READY@@";
const RESULT_PREFIX: &str = "@@ECHO-JAVAC-RESULT@@";
const UNAVAILABLE_PREFIX: &str = "@@ECHO-JAVAC-UNAVAILABLE@@";
const MAX_STDERR_TAIL: usize = 4096;
const COMPILER_CLASS_ENTRY: &[u8] = b"dev/echo/agent/EchoCompiler.class";

const SERVER_JVM_ARGS: &[&str] = &[
    "-Xmx320m",
    "-XX:MaxHeapFreeRatio=40",
    "-XX:MinHeapFreeRatio=20",
    "-XX:TieredStopAtLevel=1",
    "-XX:+UseSerialGC",
    "-Xshare:auto",
    "-XX:-UsePerfData",
];

struct PendingRequest {
    seq: u64,
    started_ms: u64,
}

struct Session {
    child: host::Child,
    java: String,
    jar: String,
    next_seq: u64,
    pending: Option<PendingRequest>,
    /// 已被配置/POM 变化标记为待释放：当前在途请求结束后立即终止旧进程。
    draining: bool,
    stdout_buffer: String,
    stderr_tail: String,
    ready: bool,
    last_activity_ms: u64,
}

thread_local! {
    static SESSIONS: RefCell<BTreeMap<String, Session>> = RefCell::new(BTreeMap::new());
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PollOutcome {
    Idle,
    Pending,
    Done { seq: u64, exit: i32, diag: CompileDiag },
    Unavailable { seq: Option<u64>, reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct CompileDiag {
    pub(super) javac_ms: Option<u64>,
    pub(super) reused: Option<bool>,
}

impl CompileDiag {
    pub(super) fn readable(&self) -> String {
        match (self.javac_ms, self.reused) {
            (Some(ms), Some(true)) => format!("实际 javac {ms}ms，复用文件管理器"),
            (Some(ms), Some(false)) => format!("实际 javac {ms}ms，未复用文件管理器"),
            (Some(ms), None) => format!("实际 javac {ms}ms"),
            (None, Some(true)) => "复用文件管理器（未返回实际 javac 耗时）".into(),
            (None, Some(false)) => "未复用文件管理器（未返回实际 javac 耗时）".into(),
            (None, None) => "未返回常驻 javac 内部诊断".into(),
        }
    }
}

pub(super) fn poll_timer_id(root: &str) -> String {
    let canonical = canonical_root(root);
    let (a, b) = stable_hash128(&canonical);
    format!("echo-javac-server-{a:016x}{b:016x}")
}

fn session_key(root: &str) -> String {
    canonical_root(root)
}

/// 通过行缓冲接收 stdout 分块，只返回完整行；不完整尾块留待下一次 poll。
fn take_complete_lines(buffer: &mut String) -> Vec<String> {
    let mut lines = Vec::new();
    loop {
        let Some(pos) = buffer.find('\n') else { break; };
        let line: String = buffer.drain(..=pos).collect();
        lines.push(line.trim_end_matches(['\r', '\n']).to_owned());
    }
    lines
}

fn parse_result_line(line: &str) -> Option<(u64, i32, CompileDiag)> {
    let rest = line.strip_prefix(RESULT_PREFIX)?.trim();
    let value: serde_json::Value = serde_json::from_str(rest).ok()?;
    let seq = value.get("seq")?.as_u64()?;
    let exit = value.get("exit")?.as_i64()?;
    if seq == 0 || exit < i64::from(i32::MIN) || exit > i64::from(i32::MAX) { return None; }
    let diag = CompileDiag {
        javac_ms: value.get("javac_ms").and_then(|v| v.as_u64()),
        reused: value.get("reused").and_then(|v| v.as_bool()),
    };
    Some((seq, exit as i32, diag))
}

fn jar_contains_compiler_entry(jar: &str) -> bool {
    match host::fs::read_bytes(jar) {
        Ok(bytes) => bytes.windows(COMPILER_CLASS_ENTRY.len()).any(|window| window == COMPILER_CLASS_ENTRY),
        // 手选 JAR 可能不在插件数据目录且未授予 fs.read；无法预检时允许启动，
        // 缺少入口会由进程退出明确回退原后台 javac。
        Err(_) => true,
    }
}

fn keep_alive_timer(root: &str, delay_ms: u32) -> Result<(), String> {
    host::schedule(&poll_timer_id(root), delay_ms.max(250))
        .map_err(|e| format!("调度常驻 javac 轮询定时器失败：{e}"))
}

fn kill_session(session: &Session) {
    let _ = session.child.kill();
}

/// 配置/POM/依赖变化时的平滑释放：空闲立即终止并取消定时器；
/// 有在途请求时等待本次结果返回后再终止旧进程，避免丢弃在途 session 导致忙态卡死。
pub(super) fn release(root: &str) {
    let key = session_key(root);
    let removed = SESSIONS.with(|sessions| {
        let mut guard = sessions.borrow_mut();
        match guard.get_mut(&key) {
            Some(session) if session.pending.is_some() => {
                session.draining = true;
                None
            }
            Some(_) => guard.remove(&key),
            None => None,
        }
    });
    if let Some(session) = removed {
        kill_session(&session);
        host::cancel_schedule(&poll_timer_id(root));
    } else {
        let still_alive = SESSIONS.with(|sessions| sessions.borrow().contains_key(&key));
        if !still_alive { host::cancel_schedule(&poll_timer_id(root)); }
    }
}

/// 立即终止并移除常驻编译进程并取消定时器；项目关闭、停用、重置、插件停用等清理场景调用。
pub(super) fn release_now(root: &str) {
    let key = session_key(root);
    let removed = SESSIONS.with(|sessions| sessions.borrow_mut().remove(&key));
    if let Some(session) = removed {
        kill_session(&session);
    }
    host::cancel_schedule(&poll_timer_id(root));
}

/// 插件停用时释放全部项目的常驻编译进程。
pub(super) fn release_all() {
    let removed: Vec<(String, Session)> = SESSIONS.with(|sessions| std::mem::take(&mut *sessions.borrow_mut()).into_iter().collect());
    for (key, session) in removed {
        kill_session(&session);
        host::cancel_schedule(&poll_timer_id(&key));
    }
}

fn cleanup_expired_sessions(now: u64) -> Result<(), String> {
    let mut expired_keys: Vec<String> = Vec::new();
    SESSIONS.with(|sessions| {
        for (key, session) in sessions.borrow().iter() {
            if session.pending.is_none() && now.saturating_sub(session.last_activity_ms) >= IDLE_RELEASE_MS {
                expired_keys.push(key.clone());
            }
        }
    });
    for key in expired_keys {
        let removed = SESSIONS.with(|sessions| sessions.borrow_mut().remove(&key));
        if let Some(session) = removed {
            kill_session(&session);
            host::cancel_schedule(&poll_timer_id(&key));
        }
    }
    Ok(())
}

fn make_room_for_new_session(now: u64) -> Result<(), String> {
    let over = SESSIONS.with(|sessions| {
        let guard = sessions.borrow();
        guard.len() >= MAX_SESSION_PROCESSES
    });
    if !over { return Ok(()); }
    // 优先释放最久未使用的闲置进程；全部在编译中则明确回退，不杀在途编译。
    let candidate = SESSIONS.with(|sessions| {
        let guard = sessions.borrow();
        guard.iter()
            .filter(|(_, s)| s.pending.is_none())
            .min_by_key(|(_, s)| s.last_activity_ms)
            .map(|(key, _)| key.clone())
    });
    let Some(key) = candidate else {
        return Err(format!("常驻 javac 占用已达上限（{MAX_SESSION_PROCESSES}）且均在编译中"));
    };
    let _ = now;
    let removed = SESSIONS.with(|sessions| sessions.borrow_mut().remove(&key));
    if let Some(session) = removed {
        kill_session(&session);
        host::cancel_schedule(&poll_timer_id(&key));
    }
    Ok(())
}

fn build_command(java: &str, jar: &str, warmup: bool, warmup_argfile: Option<&str>) -> host::Command {
    let mut cmd = host::Command::new(java);
    for arg in SERVER_JVM_ARGS { cmd = cmd.arg(arg); }
    cmd = cmd.arg("-cp").arg(jar).arg("dev.echo.agent.EchoCompiler");
    if warmup {
        cmd = cmd.arg("--warmup");
        if let Some(argfile) = warmup_argfile.filter(|s| !s.trim().is_empty()) {
            cmd = cmd.arg("--warmup-argfile").arg(argfile);
        }
    }
    cmd
}

/// submit 与预启动共用的会话创建逻辑：校验项目/Java/JAR，切换路径时释放旧进程，
/// 仅在会话不存在时启动新进程；预启动实例额外传 --warmup（可选带 --warmup-argfile），正常编译不传。
fn ensure_session(p: &Project, root: &str, java: &str, jar: &str, now: u64, warmup: bool, warmup_argfile: Option<&str>) -> Result<(), String> {
    cleanup_expired_sessions(now)?;
    let project_root = p.root().map_err(|e| format!("无法确认常驻 javac 对应项目：{e}"))?;
    if crate::canonical_root(&project_root) != crate::canonical_root(root) {
        return Err(format!("常驻 javac 项目根不匹配：{project_root}（期望 {root}）"));
    }
    if java.trim().is_empty() {
        return Err("未找到可用 JDK java 程序".into());
    }
    if !jar_contains_compiler_entry(jar) {
        return Err(format!("Agent JAR 缺少 EchoCompiler 入口：{jar}"));
    }
    let key = session_key(root);
    // 同一项目切换 JDK/Agent 路径时先释放旧进程，确保使用正确 JDK 与新 JAR。
    let mismatch = SESSIONS.with(|sessions| {
        sessions.borrow().get(&key).is_some_and(|s| s.java != java || s.jar != jar)
    });
    if mismatch { release(root); }
    let exists = SESSIONS.with(|sessions| sessions.borrow().contains_key(&key));
    if !exists {
        make_room_for_new_session(now)?;
        let cmd = build_command(java, jar, warmup, warmup_argfile);
        let child = host::start(&cmd, Some(p)).map_err(|e| format!("启动常驻 javac 失败：{e}"))?;
        SESSIONS.with(|sessions| {
            sessions.borrow_mut().insert(key.clone(), Session {
                child,
                java: java.to_owned(),
                jar: jar.to_owned(),
                next_seq: 1,
                pending: None,
                draining: false,
                stdout_buffer: String::new(),
                stderr_tail: String::new(),
                ready: false,
                last_activity_ms: now,
            });
        });
    }
    Ok(())
}

/// 自动编译防抖期间预启动常驻 javac：仅在没有会话时创建带 --warmup 的进程，
/// 不发送请求、不产生 seq/结果，并复用同一轮询定时器做 60 秒空闲释放；
/// 已存在直接跳过，不读取/提取 JAR。
pub(super) fn prewarm(p: &Project, root: &str, java: &str, jar: &str, now: u64, warmup_argfile: Option<&str>) -> Result<bool, String> {
    if has_session(root) { return Ok(false); }
    ensure_session(p, root, java, jar, now, true, warmup_argfile)?;
    if let Err(reason) = keep_alive_timer(root, IDLE_RELEASE_MS as u32) {
        release_now(root);
        return Err(format!("{reason}，已终止预启动常驻 javac 进程"));
    }
    Ok(true)
}

/// 向当前项目的常驻 javac 提交一次编译请求（读取已有 @argfile），返回请求序号。
/// 任一步不可用都返回 Err，由调用方明确回退原后台 javac；不会同步等待编译完成。
pub(super) fn submit(p: &Project, root: &str, java: &str, jar: &str, argfile: &str, now: u64) -> Result<u64, String> {
    ensure_session(p, root, java, jar, now, false, None)?;
    let key = session_key(root);
    let seq = SESSIONS.with(|sessions| {
        let mut guard = sessions.borrow_mut();
        let Some(session) = guard.get_mut(&key) else { return Err("常驻 javac 会话丢失".to_owned()); };
        if session.pending.is_some() { return Err("常驻 javac 已有在途请求".to_owned()); }
        let seq = session.next_seq;
        session.next_seq = session.next_seq.saturating_add(1);
        session.pending = Some(PendingRequest { seq, started_ms: now });
        session.last_activity_ms = now;
        let line = format!("{seq}\t{argfile}\n");
        if let Err(e) = session.child.write(&line) {
            return Err(format!("写入常驻 javac 请求失败：{e}"));
        }
        Ok(seq)
    });
    match seq {
        Ok(seq) => {
            if let Err(reason) = keep_alive_timer(root, POLL_MS) {
                release_now(root);
                return Err(reason);
            }
            Ok(seq)
        }
        Err(reason) => {
            release(root);
            Err(reason)
        }
    }
}

fn unavailable_reason(stderr_tail: &str, prefix: &str) -> String {
    let tail = stderr_tail.trim();
    if tail.is_empty() { prefix.to_owned() } else { format!("{prefix}（stderr 末尾：{}）", compact_tail(tail)) }
}

fn compact_tail(text: &str) -> String {
    let cleaned = text.replace(['\r', '\n'], " ");
    if cleaned.chars().count() > 240 {
        format!("{}…", cleaned.chars().take(239).collect::<String>())
    } else {
        cleaned
    }
}

fn poll_session(session: &mut Session, now: u64) -> (PollOutcome, bool) {
    let mut stdout_piece = String::new();
    let mut stderr_piece = String::new();
    let mut status: Option<i32> = None;
    // 非阻塞读取当前可用分块（最多若干块，避免长输出占满单次回调）。
    for _ in 0..32 {
        match session.child.poll(256 * 1024) {
            Ok(chunk) => {
                stdout_piece.push_str(&chunk.stdout);
                stderr_piece.push_str(&chunk.stderr);
                status = chunk.status;
                if chunk.stdout.is_empty() && chunk.stderr.is_empty() { break; }
            }
            Err(e) => {
                return (
                    PollOutcome::Unavailable {
                        seq: session.pending.as_ref().map(|p| p.seq),
                        reason: format!("轮询常驻 javac 输出失败：{e}"),
                    },
                    false,
                );
            }
        }
    }
    session.stdout_buffer.push_str(&stdout_piece);
    if !stderr_piece.is_empty() {
        session.stderr_tail.push_str(&stderr_piece);
        if session.stderr_tail.len() > MAX_STDERR_TAIL {
            let cut = session.stderr_tail.len() - MAX_STDERR_TAIL;
            let boundary = session.stderr_tail.floor_char_boundary(cut);
            session.stderr_tail.drain(..boundary);
        }
    }
    for line in take_complete_lines(&mut session.stdout_buffer) {
        if line == READY_PREFIX {
            session.ready = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix(UNAVAILABLE_PREFIX) {
            return (
                PollOutcome::Unavailable {
                    seq: session.pending.as_ref().map(|p| p.seq),
                    reason: unavailable_reason(&session.stderr_tail, rest.trim()),
                },
                false,
            );
        }
        if let Some((seq, exit, diag)) = parse_result_line(&line) {
            let Some(pending) = session.pending.as_ref() else {
                // 无在途请求的迟到/重复结果直接忽略，不覆盖当前状态。
                continue;
            };
            if pending.seq != seq {
                // 请求与结果序号必须匹配；旧结果忽略，继续等待当前请求。
                continue;
            }
            session.pending = None;
            session.last_activity_ms = now;
            return (PollOutcome::Done { seq, exit, diag }, true);
        }
    }
    if let Some(code) = status {
        let reason = unavailable_reason(&session.stderr_tail, &format!("常驻 javac 进程已退出（状态 {code}）"));
        return (
            PollOutcome::Unavailable { seq: session.pending.as_ref().map(|p| p.seq), reason },
            false,
        );
    }
    if let Some(pending) = session.pending.as_ref() {
        if now.saturating_sub(pending.started_ms) >= REQUEST_TIMEOUT_MS {
            return (
                PollOutcome::Unavailable {
                    seq: Some(pending.seq),
                    reason: format!("常驻 javac 请求超时（{}ms）", REQUEST_TIMEOUT_MS),
                },
                false,
            );
        }
        return (PollOutcome::Pending, true);
    }
    (PollOutcome::Idle, true)
}

/// 非阻塞轮询某项目的常驻 javac 输出，并按结果安排下一次轮询或闲置释放定时器。
pub(super) fn poll(root: &str, now: u64) -> PollOutcome {
    poll_with_rearm(root, now, true)
}

/// 事件批末的额外非阻塞读取：结果已完成/不可用时仍走原释放、校验与回退路径；
/// 请求未完成时只回写会话状态，不改动/推迟已有轮询定时器。
pub(super) fn poll_early(root: &str, now: u64) -> PollOutcome {
    poll_with_rearm(root, now, false)
}

fn poll_with_rearm(root: &str, now: u64, rearm_pending: bool) -> PollOutcome {
    let key = session_key(root);
    let mut session = SESSIONS.with(|sessions| sessions.borrow_mut().remove(&key));
    let Some(mut current) = session.take() else {
        // 定时器触发但会话已被移除：交由调用方按现有不可用路径恢复/回退，不能遗留忙态。
        return PollOutcome::Unavailable { seq: None, reason: "常驻 javac 会话已缺失".into() };
    };
    let (outcome, keep) = poll_session(&mut current, now);
    match &outcome {
        PollOutcome::Pending | PollOutcome::Idle if !rearm_pending => {
            SESSIONS.with(|sessions| { sessions.borrow_mut().insert(key.clone(), current); });
            outcome
        }
        PollOutcome::Pending => {
            let seq = current.pending.as_ref().map(|p| p.seq);
            if let Err(reason) = keep_alive_timer(root, POLL_MS) {
                kill_session(&current);
                host::cancel_schedule(&poll_timer_id(root));
                return PollOutcome::Unavailable {
                    seq,
                    reason: format!("{reason}，已终止常驻 javac 进程"),
                };
            }
            SESSIONS.with(|sessions| { sessions.borrow_mut().insert(key.clone(), current); });
            outcome
        }
        PollOutcome::Done { .. } | PollOutcome::Idle => {
            if keep && !current.draining {
                let idle_for = now.saturating_sub(current.last_activity_ms);
                if idle_for >= IDLE_RELEASE_MS {
                    kill_session(&current);
                    host::cancel_schedule(&poll_timer_id(root));
                } else {
                    let remaining = IDLE_RELEASE_MS.saturating_sub(idle_for).max(POLL_MS as u64);
                    if keep_alive_timer(root, remaining.min(u32::MAX as u64) as u32).is_err() {
                        // 空闲调度失败直接释放进程，不能留下无人轮询的孤儿会话。
                        kill_session(&current);
                        host::cancel_schedule(&poll_timer_id(root));
                    } else {
                        SESSIONS.with(|sessions| { sessions.borrow_mut().insert(key.clone(), current); });
                    }
                }
            } else {
                kill_session(&current);
                host::cancel_schedule(&poll_timer_id(root));
            }
            outcome
        }
        PollOutcome::Unavailable { .. } => {
            kill_session(&current);
            host::cancel_schedule(&poll_timer_id(root));
            outcome
        }
    }
}

pub(super) fn pending_seq(root: &str) -> Option<u64> {
    let key = session_key(root);
    SESSIONS.with(|sessions| sessions.borrow().get(&key).and_then(|s| s.pending.as_ref().map(|p| p.seq)))
}

pub(super) fn has_session(root: &str) -> bool {
    let key = session_key(root);
    SESSIONS.with(|sessions| sessions.borrow().contains_key(&key))
}

#[cfg(test)]
fn clear_pending_for_test(root: &str, now: u64) {
    let key = session_key(root);
    SESSIONS.with(|sessions| {
        if let Some(session) = sessions.borrow_mut().get_mut(&key) {
            session.pending = None;
            session.last_activity_ms = now;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn test_project(mock: &MockHost, root: &str) -> Project {
        mock.set_project_root(Some(root));
        mock.invocation().project().unwrap()
    }

    #[test]
    fn line_buffer_reassembles_fragmented_chunks_and_matching_result() {
        let mut buffer = String::new();
        buffer.push_str("@@ECHO-JAVAC-READY@@\n@@ECHO-JAVAC-RESULT@@ {\"seq\":1,");
        assert!(take_complete_lines(&mut buffer).iter().all(|line| line == READY_PREFIX));
        buffer.push_str("\"exit\":0}\n");
        let lines = take_complete_lines(&mut buffer);
        assert_eq!(lines.len(), 1);
        assert_eq!(parse_result_line(&lines[0]), Some((1, 0, CompileDiag::default())));
        assert!(take_complete_lines(&mut buffer).is_empty());
        assert_eq!(parse_result_line("@@ECHO-JAVAC-RESULT@@ {\"seq\":2,\"exit\":1}"), Some((2, 1, CompileDiag::default())));
        let diag_line = "@@ECHO-JAVAC-RESULT@@ {\"seq\":3,\"exit\":0,\"javac_ms\":42,\"reused\":true}";
        let (_, _, diag) = parse_result_line(diag_line).unwrap();
        assert_eq!(diag, CompileDiag { javac_ms: Some(42), reused: Some(true) });
        assert_eq!(diag.readable(), "实际 javac 42ms，复用文件管理器");
        let diag_line = "@@ECHO-JAVAC-RESULT@@ {\"seq\":4,\"exit\":1,\"javac_ms\":7,\"reused\":false}";
        let (_, _, diag) = parse_result_line(diag_line).unwrap();
        assert_eq!(diag.readable(), "实际 javac 7ms，未复用文件管理器");
        assert_eq!(parse_result_line("@@ECHO-JAVAC-RESULT@@ {\"seq\":0,\"exit\":0}"), None);
        assert_eq!(parse_result_line("@@ECHO-JAVAC-RESULT@@ not-json"), None);
    }

    #[test]
    fn submit_requires_compiler_entry_and_writes_request_numbered_to_child() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        let bad = "/openidea/plugin-data/mock/files/echo-agent-bad.jar";
        let good = "/openidea/plugin-data/mock/files/echo-agent-good.jar";
        mock.add_external_file(bad, "no compiler entry");
        let p = test_project(&mock, "/project");
        let err = submit(&p, "/project", "java", bad, "/project/.echo-agent/javac.argfile", 1_000).unwrap_err();
        assert!(err.contains("EchoCompiler") || err.contains("启动常驻 javac"), "{err}");
        // 新 JAR 含入口字节标记：MockHost 的 start 建立子进程并记录请求序号。
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        let seq = submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 2_000).unwrap();
        assert_eq!(seq, 1);
        assert_eq!(pending_seq("/project"), Some(1));
        // 重复提交同一项目在途时拒绝，不创建第二个进程。
        let busy = submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 2_100).unwrap_err();
        assert!(busy.contains("在途") || busy.contains("会话"), "{busy}");
        release_now("/project");
        assert_eq!(pending_seq("/project"), None);
    }

    #[test]
    fn idle_session_is_released_and_timer_cancelled_without_killing_active_request() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        let good = "/openidea/plugin-data/mock/files/echo-agent-good.jar";
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        let p = test_project(&mock, "/project");
        let seq = submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 1_000).unwrap();
        assert_eq!(seq, 1);
        // 仍有在途请求时（在请求超时前）不得因空闲释放逻辑终止进程。
        assert_eq!(poll("/project", 1_000 + REQUEST_TIMEOUT_MS - 1), PollOutcome::Pending);
        assert_eq!(pending_seq("/project"), Some(1));
        // 请求完成后的闲置超时才释放进程并取消定时器。
        clear_pending_for_test("/project", 5_000);
        assert_eq!(poll("/project", 5_000 + IDLE_RELEASE_MS), PollOutcome::Idle);
        assert_eq!(pending_seq("/project"), None);
        assert!(!mock.timers().contains_key(&poll_timer_id("/project")));
    }

    #[test]
    fn release_drains_in_flight_request_then_cleans_up_and_idle_releases_immediately() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        let good = "/openidea/plugin-data/mock/files/echo-agent-good.jar";
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        // 利用 MockHost 子进程 write 回声制造完整 RESULT 行，覆盖 Child 输出到会话完成。
        let argfile = "\n@@ECHO-JAVAC-RESULT@@ {\"seq\":1,\"exit\":0}\n";
        let p = test_project(&mock, "/project");
        assert_eq!(submit(&p, "/project", "java", good, argfile, 1_000).unwrap(), 1);
        assert!(has_session("/project"));
        assert!(mock.timers().contains_key(&poll_timer_id("/project")));
        // POM/配置变化触发平滑释放：在途请求不得被直接丢弃。
        release("/project");
        assert!(has_session("/project"), "在途请求应保留会话直到结果返回");
        assert_eq!(pending_seq("/project"), Some(1));
        assert!(mock.timers().contains_key(&poll_timer_id("/project")), "在途期间仍需保留轮询定时器");
        assert_eq!(poll("/project", 2_000), PollOutcome::Done { seq: 1, exit: 0, diag: CompileDiag::default() });
        assert!(!has_session("/project"), "在途结束后必须释放旧进程");
        assert!(!mock.timers().contains_key(&poll_timer_id("/project")), "释放后取消轮询定时器");

        // 释放后可重新启动新会话并编译。
        assert_eq!(submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 3_000).unwrap(), 1);
        assert!(has_session("/project"));
        // 空闲状态触发释放：立即终止进程并取消定时器。
        clear_pending_for_test("/project", 4_000);
        release("/project");
        assert!(!has_session("/project"));
        assert!(!mock.timers().contains_key(&poll_timer_id("/project")));
    }

    #[test]
    fn poll_with_missing_session_reports_unavailable_instead_of_idle() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        let good = "/openidea/plugin-data/mock/files/echo-agent-good.jar";
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        let p = test_project(&mock, "/project");
        submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 1_000).unwrap();
        release_now("/project");
        assert!(!has_session("/project"));
        match poll("/project", 2_000) {
            PollOutcome::Unavailable { seq, reason } => {
                assert_eq!(seq, None);
                assert!(reason.contains("会话"), "{reason}");
            }
            other => panic!("会话缺失应返回 Unavailable 供回退，实际 {other:?}"),
        }
    }

    #[test]
    fn keep_alive_schedule_failure_terminates_worker_on_start_poll_and_idle() {
        // 初次调度失败：submit 明确报错并释放刚启动的进程会话。
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        let good = "/openidea/plugin-data/mock/files/echo-agent-good.jar";
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        for i in 0..16 { host::schedule(&format!("fill-{i}"), 1_000).unwrap(); }
        let p = test_project(&mock, "/project");
        let err = submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 1_000).unwrap_err();
        assert!(err.contains("调度"), "{err}");
        assert!(!has_session("/project"), "初次轮询调度失败必须终止 worker");
        assert!(!mock.timers().contains_key(&poll_timer_id("/project")));

        // 后续轮询调度失败：返回 Unavailable 供调用方回退，并终止 worker。
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        let p = test_project(&mock, "/project");
        let seq = submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 1_000).unwrap();
        host::cancel_schedule(&poll_timer_id("/project"));
        for i in 0..16 { host::schedule(&format!("later-{i}"), 1_000).unwrap(); }
        match poll("/project", 2_000) {
            PollOutcome::Unavailable { seq: Some(got), reason } => {
                assert_eq!(got, seq);
                assert!(reason.contains("调度"), "{reason}");
            }
            other => panic!("后续轮询调度失败应返回 Unavailable，实际 {other:?}"),
        }
        assert!(!has_session("/project"), "后续轮询调度失败必须终止 worker");
        assert!(!mock.timers().contains_key(&poll_timer_id("/project")));

        // 空闲调度失败：直接释放会话，不留下无人轮询的进程。
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        let p = test_project(&mock, "/project");
        submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 1_000).unwrap();
        clear_pending_for_test("/project", 5_000);
        host::cancel_schedule(&poll_timer_id("/project"));
        for i in 0..16 { host::schedule(&format!("idle-{i}"), 1_000).unwrap(); }
        assert_eq!(poll("/project", 5_000), PollOutcome::Idle);
        assert!(!has_session("/project"), "空闲调度失败必须释放进程");
        assert!(!mock.timers().contains_key(&poll_timer_id("/project")));
    }

    #[test]
    fn build_command_passes_warmup_only_for_prestarted_instance() {
        let normal = build_command("java", "/opt/echo-agent.jar", false, Some("/project/.echo-agent/javac.argfile"));
        assert_eq!(normal.program, "java");
        assert!(normal.args.iter().any(|a| a == "-Xmx320m"));
        assert!(normal.args.iter().any(|a| a == "dev.echo.agent.EchoCompiler"));
        assert!(!normal.args.iter().any(|a| a == "--warmup"));
        assert!(!normal.args.iter().any(|a| a == "--warmup-argfile"));
        let warmed = build_command("java", "/opt/echo-agent.jar", true, None);
        assert_eq!(warmed.args.last().map(String::as_str), Some("--warmup"));
        assert_eq!(warmed.args.iter().filter(|a| a.as_str() == "--warmup").count(), 1);
        assert!(!warmed.args.iter().any(|a| a == "--warmup-argfile"));
        let warmed_argfile = build_command("java", "/opt/echo-agent.jar", true, Some("/project/.echo-agent/javac.argfile"));
        let pos = warmed_argfile.args.iter().position(|a| a == "--warmup-argfile").expect("预启动应附带 --warmup-argfile");
        assert_eq!(warmed_argfile.args.get(pos + 1).map(String::as_str), Some("/project/.echo-agent/javac.argfile"));
    }

    #[test]
    fn prewarm_starts_one_idle_session_without_fake_seq_and_releases_after_idle_timeout() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        let good = "/openidea/plugin-data/mock/files/echo-agent-good.jar";
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        let p = test_project(&mock, "/project");
        assert!(prewarm(&p, "/project", "java", good, 1_000, None).unwrap());
        assert!(has_session("/project"));
        assert_eq!(pending_seq("/project"), None, "预热不得产生虚假在途 seq");
        assert!(mock.process_runs().is_empty(), "预启动不执行同步进程等待");
        assert_eq!(mock.timers().get(&poll_timer_id("/project")).copied(), Some(IDLE_RELEASE_MS as u32));
        // 已存在会话直接跳过，即使传入另一 JAR 也不重复校验/提取/启动。
        assert!(!prewarm(&p, "/project", "java", "/missing/prewarm.jar", 2_000, None).unwrap());
        assert_eq!(pending_seq("/project"), None);
        assert_eq!(mock.timers().get(&poll_timer_id("/project")).copied(), Some(IDLE_RELEASE_MS as u32));
        // 60 秒空闲后由同一轮询定时器释放进程并取消定时器。
        assert_eq!(poll("/project", 1_000 + IDLE_RELEASE_MS), PollOutcome::Idle);
        assert!(!has_session("/project"));
        assert!(!mock.timers().contains_key(&poll_timer_id("/project")));
    }

    #[test]
    fn early_poll_keeps_pending_timer_and_reads_completed_result_without_extra_timer() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        let good = "/openidea/plugin-data/mock/files/echo-agent-good.jar";
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        let p = test_project(&mock, "/project");
        assert_eq!(submit(&p, "/project", "java", good, "/project/.echo-agent/javac.argfile", 1_000).unwrap(), 1);
        // 已有轮询定时器不得被未完成的提前读取改写或推迟。
        host::schedule(&poll_timer_id("/project"), 777).unwrap();
        assert_eq!(poll_early("/project", 1_500), PollOutcome::Pending);
        assert_eq!(pending_seq("/project"), Some(1));
        assert_eq!(mock.timers().get(&poll_timer_id("/project")).copied(), Some(777));
        release_now("/project");

        // 模拟结果落盘：提前读取返回完成，并沿用既有空闲释放路径。
        let argfile = "\n@@ECHO-JAVAC-RESULT@@ {\"seq\":1,\"exit\":0}\n";
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "process:java",
        ]);
        mock.add_external_file(good, "jar:dev/echo/agent/EchoCompiler.class");
        let p = test_project(&mock, "/project");
        assert_eq!(submit(&p, "/project", "java", good, argfile, 1_000).unwrap(), 1);
        assert_eq!(poll_early("/project", 1_500), PollOutcome::Done { seq: 1, exit: 0, diag: CompileDiag::default() });
        assert_eq!(pending_seq("/project"), None);
        assert!(has_session("/project"), "完成后仍按原逻辑保留到空闲释放");
        release_now("/project");
    }
}
