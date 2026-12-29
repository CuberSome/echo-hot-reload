//! Project-scoped idle compilation; state survives plugin instance reclamation.
use super::*;
use openidea_plugin::{Event, EventKind, NotificationAction, NotificationLevel, StatusItem};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// 事件无手动/自动来源字段：文档输入防抖 800ms，保存事件加速到约 100ms，
/// 单文件 FilesChanged 200ms（均低于宿主 250ms 下限，避免定时器二次等待），
/// 真实多文件 FilesChanged 与超阈值合并仍保持 1200ms 末次防抖；手动编译仍然立即执行。
const IDLE_MS: u64 = 1_200;
const DOCUMENT_IDLE_MS: u64 = 800;
const SAVE_FAST_MS: u64 = 100;
const FILES_CHANGED_SINGLE_MS: u64 = 200;
/// 连续同文件快速触发与上次成功编译启动时间的最小间隔。
const SAME_FILE_FAST_MIN_GAP_MS: u64 = 300;
const AUTO_PREFIX: &str = "auto:project:";
const REACTOR_PREFIX: &str = "reactor:project:";
/// 单批事件同步读取源码指纹、批量编译基线捕获与退出复检的不同 Java 文件上限；
/// 超过后不逐个同步读文件，直接合并入待编译集合走一次 Maven 增量编译，并提示手动检查产物。
const MAX_SYNC_FINGERPRINT_READS: usize = 64;

#[cfg(test)]
thread_local! {
    static SYNC_JAVA_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_sync_java_read() {
    SYNC_JAVA_READS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn reset_sync_java_reads() {
    SYNC_JAVA_READS.with(|count| count.set(0));
}

#[cfg(test)]
fn sync_java_reads() -> usize {
    SYNC_JAVA_READS.with(|count| count.get())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct CompileIssue {
    pub(super) module: String,
    pub(super) classes: String,
    pub(super) reason: String,
    /// 同名迁包残留的旧目录路径 class（模块相对路径）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) stale_old: Option<String>,
    /// 源码 package 声明对应的新路径 class（模块相对路径）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) stale_new: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct State {
    enabled: bool,
    #[serde(default)]
    manual_override: Option<bool>,
    dirty_at: Option<u64>,
    /// 当前 dirty_at 使用的防抖毫秒数；旧状态缺失时按 IDLE_MS 处理。
    #[serde(default)]
    dirty_delay_ms: Option<u64>,
    /// 已排定自动编译定时器对应的逻辑截止时间（dirty_at + idle_ms）。
    #[serde(default)]
    timer_deadline: Option<u64>,
    /// 已排定自动编译定时器的目标触发时间（毫秒），用于避免同截止时间重复重置宿主定时器。
    #[serde(default)]
    timer_due_at: Option<u64>,
    running: Option<String>,
    #[serde(default)]
    fingerprints: BTreeMap<String, Option<u64>>,
    last_compile_at: Option<u64>,
    compile_started_at: Option<u64>,
    /// 待快速编译的 `.java` 绝对路径。资源文件（xml/yaml）不进这里，仍交给 Maven。
    #[serde(default)]
    pending: BTreeSet<String>,
    /// 已请求宿主在下一次定时事件中执行 `debug.reloadChangedClasses`。
    /// 延迟到定时器再调用，避免在 run-exited 回调里同步重入宿主。
    #[serde(default)]
    reload_pending: bool,
    /// 最近一次编译已产出新 class，但 fat jar 还没重新打包。
    #[serde(default)]
    jar_stale: bool,
    /// 正在运行的后台 Fat Jar 打包任务 id（RunStarted 的 id）。
    #[serde(default)]
    package_running: Option<String>,
    /// 正在运行的调试服务任务 id；运行期间不覆盖 jar，只做热重定义。
    #[serde(default)]
    app_running: Option<String>,
    /// 成功编译序号；每次成功编译 +1，用来判断打包期间是否又有了新改动。
    #[serde(default)]
    compile_seq: u64,
    /// 当前打包任务对应的编译序号。
    #[serde(default)]
    package_seq: Option<u64>,
    /// 插件「运行服务」触发打包后，打包成功时是否需要自动启动 app。
    #[serde(default)]
    start_after_package: bool,
    /// 已向宿主发出的 app 启动请求 id；RunStarted 到达前用它阻止快速双击重复启动。
    #[serde(default)]
    pending_run: Option<String>,
    /// 最近一次运行服务结算结果（true=正常退出，false=失败/被停止）。
    #[serde(default)]
    last_run_ok: Option<bool>,
    /// 最近一次 app 退出的可观察结果；用于区分退出码未知、实际退出码与用户停止，不在失败时猜测原因。
    #[serde(default)]
    last_run_exit: Option<RunExit>,
    /// 最近一次编译结算结果（true=成功，false=失败）；失败后状态栏回落到开关状态并允许重试。
    #[serde(default)]
    last_compile_ok: Option<bool>,
    /// 最近一次成功编译耗时（毫秒），用于状态栏紧凑显示。
    #[serde(default)]
    last_compile_ms: Option<u64>,
    /// 最近一次成功编译的唯一单文件（规范化路径键）；多文件/资源同步/首轮缺失时清空。
    #[serde(default)]
    last_single_file: Option<String>,
    /// 最近一次成功编译对应的启动时间（毫秒时间戳），用于连续同文件快速触发的最短间隔判断。
    #[serde(default)]
    last_compile_started_at: Option<u64>,
    /// 最近一次常驻 javac 的可读诊断（实际 javac 耗时与文件管理器复用标志）；总耗时仍以 last_compile_ms 为准。
    #[serde(default)]
    last_compiler_diag: Option<String>,
    /// 最近一次成功结果是纯资源同步（未启动 Maven）而非编译；用于状态栏区分同步与编译。
    #[serde(default)]
    last_sync_only: bool,
    /// 纯资源同步后的生效提示（如等待回执/待手动重启）；匹配回执后以实际回执为准。
    #[serde(default)]
    last_sync_note: Option<String>,
    /// 编译请求已受理、尚未进入宿主运行任务或快速编译完成。
    #[serde(default)]
    compile_requested: bool,
    /// 最后一次由当前插件实例确认（事件到达或主动发起）的瞬态字段归属；
    /// 旧存储缺少该字段或值不是当前实例时，瞬态 id 只作提示，不能当作已确认的在途请求。
    #[serde(default)]
    tracked_by: Option<u64>,
    /// 最近一次编译产物检查发现的异常模块；只记录事实与目标目录，不猜测删除者。
    #[serde(default)]
    compile_issues: Vec<CompileIssue>,
    /// 正在执行修复编译的模块路径；非空表示当前 compile 任务属于修复。
    #[serde(default)]
    repair_modules: Vec<String>,
    /// 本次修复是否使用受限模块级 clean 重建（仅确认同名迁包残留时启用）。
    #[serde(default)]
    repair_clean: bool,
    /// 编译前捕获的候选 class ABI（项目相对路径 -> 规范化 ABI 文本），用于判断本次编译是否含结构变更。
    #[serde(default)]
    abi_before: BTreeMap<String, String>,
    /// 本次编译涉及的候选 class（含编译前不存在的新类与嵌套类）。
    #[serde(default)]
    abi_candidates: Vec<String>,
    /// 待编译的资源改动（绝对路径），用于识别 Mapper XML/配置变更需要重启。
    #[serde(default)]
    pending_resources: BTreeSet<String>,
    /// 已交给当前 Maven 编译的 Java 改动；用于区分编译期间新到达的改动并在失败时恢复重试。
    #[serde(default)]
    inflight_pending: BTreeSet<String>,
    /// 已交给当前 Maven 编译的资源改动；编译期间新到达的资源改动留在 pending_resources 等待后续编译。
    #[serde(default)]
    inflight_resources: BTreeSet<String>,
    /// 当前是否有已捕获的在途编译快照（Maven 编译期间为 true）。
    #[serde(default)]
    inflight_active: bool,
    /// 成功编译序号（每次成功编译递增，用于避免同一编译结果反复触发自动重启）。
    #[serde(default)]
    change_seq: u64,
    /// 最近一次编译的变更分类说明（仅方法体 / 结构变更 / 资源变更）。
    #[serde(default)]
    last_change: Option<String>,
    /// 最近一次处理过的 Agent 状态更新时间，避免同一条重启提示重复触发。
    #[serde(default)]
    last_agent_restart_at: Option<u64>,
    /// 最近一次内容变更到触发编译的等待时间（毫秒，仅记录时间不记录内容）。
    #[serde(default)]
    last_change_to_compile_ms: Option<u64>,
    /// 最近一次触发编译/同步的变更起始时间（毫秒时间戳），用于计算变更到匹配回执总耗时。
    #[serde(default)]
    last_change_at: Option<u64>,
    /// 最近一次向宿主发出 debug.reloadChangedClasses 交接的时间（毫秒时间戳）。
    #[serde(default)]
    last_handoff_at: Option<u64>,
    /// 从交接请求到收到宿主 java-classes-redefined 事件的耗时（毫秒）。
    #[serde(default)]
    last_handoff_to_redefined_ms: Option<u64>,
    /// 后台生成启动模块 runtime 依赖的宿主任务 id（`pending` 表示请求已落盘）。
    #[serde(default)]
    deps_running: Option<String>,
    /// 发起依赖任务时的缓存指纹；完成后必须仍与当前指纹一致，防止误用过期结果。
    #[serde(default)]
    deps_key: Option<String>,
    /// 依赖任务完成后是否需要自动继续启动服务一次。
    #[serde(default)]
    deps_start_after: bool,
    /// 依赖任务请求对应的主类。
    #[serde(default)]
    deps_main_class: Option<String>,
    /// 后台 javac 任务编译的源码文件与模块；完成后用于核验产物。
    #[serde(default)]
    javac_files: Vec<String>,
    #[serde(default)]
    javac_module: Option<String>,
    /// 常驻 javac 不可用时回退原后台 javac 所需的参数（稳定 @argfile）。
    #[serde(default)]
    javac_args: Vec<String>,
    /// 本轮编译前目标 class 基线；javac/Maven 退出后据此确认目标 class 确实被本轮更新。
    #[serde(default)]
    compile_baseline: Vec<fast::TargetBaseline>,
    /// 大批量不同路径文件事件触发：下一次编译直接走 Maven 增量编译，不逐个读取指纹或走单文件 javac 快路径。
    #[serde(default)]
    force_maven_compile: bool,
    /// 最近一次编译涉及的不同 Java 文件数超过同步核验上限，未逐项核验产物，需手动检查。
    #[serde(default)]
    unverified_java: Option<usize>,
}

/// app 运行结束的可观察结果；Unknown 表示宿主没有提供退出码。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum RunExit {
    Code(i32),
    Unknown,
    Killed,
    NotStarted,
}

impl Default for State {
    fn default() -> Self {
        Self {
            enabled: true,
            manual_override: None,
            dirty_at: None,
            dirty_delay_ms: None,
            timer_deadline: None,
            timer_due_at: None,
            running: None,
            fingerprints: BTreeMap::new(),
            last_compile_at: None,
            compile_started_at: None,
            pending: BTreeSet::new(),
            reload_pending: false,
            jar_stale: false,
            package_running: None,
            app_running: None,
            compile_seq: 0,
            package_seq: None,
            start_after_package: false,
            pending_run: None,
            last_run_ok: None,
            last_run_exit: None,
            last_compile_ok: None,
            last_compile_ms: None,
            last_single_file: None,
            last_compile_started_at: None,
            last_compiler_diag: None,
            last_sync_only: false,
            last_sync_note: None,
            compile_requested: false,
            tracked_by: Some(current_instance()),
            compile_issues: Vec::new(),
            repair_modules: Vec::new(),
            repair_clean: false,
            abi_before: BTreeMap::new(),
            abi_candidates: Vec::new(),
            pending_resources: BTreeSet::new(),
            inflight_pending: BTreeSet::new(),
            inflight_resources: BTreeSet::new(),
            inflight_active: false,
            change_seq: 0,
            last_change: None,
            last_agent_restart_at: None,
            last_change_to_compile_ms: None,
            last_change_at: None,
            last_handoff_at: None,
            last_handoff_to_redefined_ms: None,
            deps_running: None,
            deps_key: None,
            deps_start_after: false,
            deps_main_class: None,
            javac_files: Vec::new(),
            javac_module: None,
            javac_args: Vec::new(),
            compile_baseline: Vec::new(),
            force_maven_compile: false,
            unverified_java: None,
        }
    }
}

impl State {
    fn has_transient(&self) -> bool {
        self.pending_run.is_some() || self.running.is_some() || self.package_running.is_some()
            || self.app_running.is_some() || self.compile_requested || self.start_after_package
            || self.deps_running.is_some() || self.deps_start_after
    }

    fn mark_tracked(&mut self) {
        self.tracked_by = Some(current_instance());
    }

    /// app 启动失败优先于旧 Agent 绿色状态与旧 Mapper 回执；只陈述退出结果并指向 Debug 控制台。
    fn run_failure_detail(&self) -> Option<String> {
        if self.last_run_ok != Some(false)
            || self.pending_run.is_some()
            || self.app_running.is_some()
            || self.package_running.is_some()
        {
            return None;
        }
        match self.last_run_exit {
            Some(RunExit::Killed) => None,
            Some(RunExit::Code(code)) => Some(format!("退出码 {code}，请到 Debug 控制台查看输出后重试。")),
            Some(RunExit::Unknown) | None => Some("退出码未知（宿主未返回退出码），请到 Debug 控制台查看输出后重试。".into()),
            Some(RunExit::NotStarted) => Some("启动请求未成功，请查看错误提示后重试。".into()),
        }
    }

    fn changed(&mut self, path: String, hash: Option<u64>, now: u64) {
        self.record_change(path.clone(), path, hash, now, IDLE_MS, false);
    }

    fn enqueue_path(&mut self, key: &str, path: &str) {
        self.pending.retain(|p| path_key(p) != key);
        self.pending_resources.retain(|p| path_key(p) != key);
        let norm = path.replace('\\', "/");
        // 只有 .java 能走 javac；资源改动没有对应编译动作，继续交给 Maven。
        if norm.ends_with(".java") { self.pending.insert(path.to_owned()); }
        else if !norm.ends_with(".kt") { self.pending_resources.insert(path.to_owned()); }
    }

    fn queued_key(&self, key: &str) -> bool {
        self.pending.iter().any(|p| path_key(p) == key)
            || self.pending_resources.iter().any(|p| path_key(p) == key)
    }

    fn record_change(
        &mut self,
        key: String,
        path: String,
        hash: Option<u64>,
        now: u64,
        delay_ms: u64,
        reschedule_same: bool,
    ) {
        if self.fingerprints.get(&key) == Some(&hash) {
            // 同内容保存回声：已入队时只把截止时间提前，绝不延后，不重复入队。
            if reschedule_same && self.enabled && self.queued_key(&key) {
                let old_deadline = self.dirty_at.map(|at| at.saturating_add(self.idle_ms()));
                let new_deadline = now.saturating_add(delay_ms);
                if old_deadline.is_none_or(|old| new_deadline < old) {
                    self.dirty_at = Some(now);
                    self.dirty_delay_ms = Some(delay_ms);
                }
            }
            return;
        }
        self.fingerprints.insert(key.clone(), hash);
        let mut delay_ms = delay_ms;
        // 跨事件连续到达的单个不同文件不能按 300ms 拆成编译风暴：
        // 已有其他待编译文件时升级为批量 1200ms，统一合并成一次编译。
        if delay_ms == FILES_CHANGED_SINGLE_MS && self.enabled
            && (!self.pending.is_empty() || !self.pending_resources.is_empty())
            && !self.queued_key(&key)
        {
            delay_ms = IDLE_MS;
        }
        self.enqueue_path(&key, &path);
        if self.enabled {
            self.dirty_at = Some(now);
            self.dirty_delay_ms = Some(delay_ms);
        }
    }

    /// 超阈值批量事件：跳过逐文件指纹读取，直接合并全部路径；清掉旧指纹保证后续事件不丢失更新。
    fn enqueue_bulk_paths(&mut self, paths: &[String], now: u64) {
        if !self.enabled || paths.is_empty() { return; }
        let keys: BTreeSet<String> = paths.iter().map(|path| path_key(path)).collect();
        self.pending.retain(|p| !keys.contains(&path_key(p)));
        self.pending_resources.retain(|p| !keys.contains(&path_key(p)));
        for path in paths {
            let key = path_key(path);
            self.fingerprints.remove(&key);
            let norm = path.replace('\\', "/");
            if norm.ends_with(".java") { self.pending.insert(path.clone()); }
            else if !norm.ends_with(".kt") { self.pending_resources.insert(path.clone()); }
        }
        self.force_maven_compile = true;
        self.dirty_at = Some(now);
        self.dirty_delay_ms = Some(IDLE_MS);
    }

    fn idle_ms(&self) -> u64 {
        self.dirty_delay_ms.unwrap_or(IDLE_MS)
    }

    fn clear_dirty(&mut self) {
        self.dirty_at = None;
        self.dirty_delay_ms = None;
        self.timer_deadline = None;
        self.timer_due_at = None;
    }

    fn record_compile_success_files(&mut self, files: &[String], started_at: Option<u64>) {
        let mut seen = BTreeSet::new();
        for file in files {
            if file.replace('\\', "/").ends_with(".java") {
                seen.insert(path_key(file));
            }
        }
        self.last_single_file = if seen.len() == 1 { seen.into_iter().next() } else { None };
        if let Some(started) = started_at {
            self.last_compile_started_at = Some(started);
        }
    }

    /// 仅上次成功处理的同一单文件、当前无积压无忙且距上次成功编译开始至少 300ms 时允许立即触发。
    fn single_file_fast_allowed(&self, current: u64) -> bool {
        if !self.enabled || self.running.is_some() || self.compile_requested
            || self.inflight_active || self.force_maven_compile
            || self.last_compile_ok != Some(true)
        {
            return false;
        }
        let path = match (self.pending.len(), self.pending_resources.len()) {
            (1, 0) => self.pending.iter().next(),
            (0, 1) => self.pending_resources.iter().next(),
            _ => None,
        };
        let Some(path) = path else { return false; };
        let key = path_key(path);
        if self.last_single_file.as_deref() != Some(key.as_str()) { return false; }
        self.last_compile_started_at.is_some_and(|started| current.saturating_sub(started) >= SAME_FILE_FAST_MIN_GAP_MS)
    }

    fn due(&self, now: u64) -> bool {
        self.enabled && self.running.is_none()
            && self.dirty_at.is_some_and(|t| now.saturating_sub(t) >= self.idle_ms())
    }

    fn started(&mut self, id: String) {
        self.running = Some(id);
        // 若请求已落盘后才收到 RunStarted，保留请求起始时间以计算真实耗时。
        self.compile_started_at.get_or_insert_with(now);
        self.clear_dirty();
    }

    fn finished(&mut self, id: &str) -> bool {
        if self.running.as_deref() != Some(id) { return false; }
        self.running = None;
        true
    }

    fn pause(&mut self) {
        self.enabled = false;
        self.clear_dirty();
    }
}

pub(super) fn run_failure_detail(root: &str) -> Result<Option<String>, Error> {
    Ok(read(root)?.run_failure_detail())
}

#[cfg(test)]
pub(crate) fn current_instance_id() -> u64 {
    current_instance()
}

fn current_instance() -> u64 {
    static ID: OnceLock<u64> = OnceLock::new();
    *ID.get_or_init(|| {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        (nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)).max(1)
    })
}

fn stale_tracking(s: &State) -> bool {
    s.has_transient() && s.tracked_by != Some(current_instance())
}

pub(super) fn tracking_unverified(root: &str) -> bool {
    read(root).map(|s| stale_tracking(&s)).unwrap_or(false)
}

/// debug 引擎且走 Maven Spring Boot 时，宿主调试器实际启动的是 fat jar。
pub(super) fn uses_debug_jar(c: &Config) -> bool {
    c.engine == "debug" && c.launch == "maven-boot"
}

pub(super) fn java_jar_arg(c: &Config) -> Option<&str> {
    let mut args = c.java_args.iter();
    loop {
        match args.next() {
            Some(arg) if arg == "-jar" => return args.next().map(String::as_str),
            Some(_) => {}
            None => return None,
        }
    }
}

/// 把 `-jar` 参数按项目根解析为项目内相对路径；外部绝对路径返回 None，交由用户手选 JAR 原样使用。
fn resolve_project_jar(root: &str, raw: &str) -> Option<String> {
    let raw = raw.trim().replace('\\', "/");
    if raw.is_empty() || raw.contains('"') || raw.chars().any(char::is_control) {
        return None;
    }
    let bytes = raw.as_bytes();
    let absolute = raw.starts_with('/')
        || (bytes.len() > 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/');
    if !absolute {
        return relative(&raw).ok().filter(|s| !s.is_empty());
    }
    let root_norm = root.trim().replace('\\', "/");
    let root_trim = root_norm.trim_end_matches('/');
    if root_trim.is_empty() { return None; }
    let fold = root_trim.contains(':') || root_trim.starts_with("//");
    let (base, path) = if fold {
        (root_trim.to_ascii_lowercase(), raw.to_ascii_lowercase())
    } else {
        (root_trim.to_owned(), raw.clone())
    };
    let rel = path.strip_prefix(&format!("{base}/"))?;
    relative(rel).ok().filter(|s| !s.is_empty())
}

/// `launch=java` 且 `-jar` 指向已配置 Maven 模块自己的 `target/*.jar` 时，视为插件可打包目标。
/// 外部手选 JAR、非 target 产物或非 Maven 工程不自动替换/打包。
pub(super) fn managed_java_jar(p: &Project, root: &str, c: &Config) -> Option<String> {
    if !matches!(c.engine.as_str(), "debug" | "echo") || c.build_tool != "mvn" || c.launch != "java" { return None; }
    let rel = resolve_project_jar(root, java_jar_arg(c)?)?;
    let (module, rest) = if let Some((module, rest)) = rel.split_once("/target/") {
        (module, rest)
    } else if let Some(rest) = rel.strip_prefix("target/") {
        ("", rest)
    } else {
        return None;
    };
    if rest.is_empty() || !rest.ends_with(".jar") { return None; }
    let app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
    let fold = windows_fs(root);
    let same_module = |a: &str, b: &str| if fold { a.eq_ignore_ascii_case(b) } else { a == b };
    let known_module = same_module(module, app)
        || c.modules.iter().any(|m| m.enabled && same_module(&m.path, module));
    if !known_module { return None; }
    let _ = p;
    Some(rel)
}

pub(super) fn uses_managed_debug_jar(p: &Project, root: &str, c: &Config) -> bool {
    if matches!(super::launch_mode(p, root, c), Ok(super::LaunchMode::Exploded { .. }) | Ok(super::LaunchMode::NeedsDeps { .. })) {
        return false;
    }
    uses_debug_jar(c) || managed_java_jar(p, root, c).is_some()
}

fn tracks_debug_jar(p: Option<&Project>, root: &str, c: &Config) -> bool {
    if let Some(p) = p {
        if matches!(super::launch_mode(p, root, c), Ok(super::LaunchMode::Exploded { .. }) | Ok(super::LaunchMode::NeedsDeps { .. })) {
            return false;
        }
    }
    uses_debug_jar(c) || p.and_then(|p| managed_java_jar(p, root, c)).is_some()
}

fn debug_jar_exists(p: Option<&Project>, root: &str, c: &Config) -> bool {
    let Some(p) = p else { return true; };
    if uses_debug_jar(c) {
        let app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
        super::debug_launch_jar(p, app).is_some_and(|rel| p.exists(&rel).unwrap_or(false))
    } else if let Some(rel) = managed_java_jar(p, root, c) {
        p.exists(&rel).unwrap_or(false)
    } else {
        true
    }
}

fn debug_jar_candidates(p: &Project, c: &Config) -> Vec<String> {
    let app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
    let pom_path = if app.is_empty() { "pom.xml".to_owned() } else { format!("{app}/pom.xml") };
    let pom = p.read_file(&pom_path).unwrap_or_default();
    let dir = if app.is_empty() { "target".to_owned() } else { format!("{app}/target") };
    fat_jar_names(&pom, app).into_iter()
        .filter(|name| !name.contains("${"))
        .filter_map(|name| relative(&format!("{dir}/{name}")).ok())
        .collect()
}

fn debug_jar_display_paths(p: Option<&Project>, root: &str, c: &Config) -> String {
    let base = root.trim().replace('\\', "/");
    let base = base.trim_end_matches('/');
    let absolute = |rel: &str| format!("{base}/{}", rel.trim_start_matches('/'));
    if let Some(p) = p {
        if let Some(rel) = managed_java_jar(p, root, c) { return absolute(&rel); }
        if uses_debug_jar(c) {
            let app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
            if let Some(rel) = find_fat_jar(p, app, root) { return absolute(&rel); }
            let candidates = debug_jar_candidates(p, c);
            if !candidates.is_empty() {
                return candidates.iter().map(|rel| absolute(rel)).collect::<Vec<_>>().join(" 或 ");
            }
        }
    }
    if let Some(rel) = java_jar_arg(c).and_then(|raw| resolve_project_jar(root, raw)) {
        return absolute(&rel);
    }
    if let Some(raw) = java_jar_arg(c) { return raw.replace('\\', "/"); }
    let app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
    absolute(&if app.is_empty() { "target".to_owned() } else { format!("{app}/target") })
}

/// 面板按钮忙态与状态栏共用的可观察活动快照。
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Activity {
    pub(super) run_requested: bool,
    pub(super) running: bool,
    pub(super) packaging: bool,
    pub(super) compiling: bool,
    pub(super) auto_enabled: bool,
}

pub(super) fn view_activity(root: &str) -> Result<Activity, Error> {
    let s = read(root)?;
    Ok(Activity {
        run_requested: s.pending_run.is_some(),
        running: s.app_running.is_some(),
        packaging: s.package_running.is_some(),
        compiling: s.running.is_some() || s.compile_requested,
        auto_enabled: s.enabled,
    })
}

/// 每个项目一个定时器 id，避免多个项目窗口互相覆盖。
fn reload_timer_id(root: &str) -> String {
    let canonical = canonical_root(root);
    let (a, b) = stable_hash128(&canonical);
    format!("echo-host-reload-{a:016x}{b:016x}")
}

/// 每个项目一个自动编译防抖定时器 id；再次调度同一 id 会覆盖旧定时器，实现末次变更防抖。
fn debounce_timer_id(root: &str) -> String {
    let canonical = canonical_root(root);
    let (a, b) = stable_hash128(&canonical);
    format!("echo-autocompile-{a:016x}{b:016x}")
}

/// 编译成功后把“重定义类”交给宿主：插件只请求一次，真正的类重定义与
/// `java-classes-redefined` 事件由 OpenIDEA 调试器完成，Echo 再据此刷新 Spring。
fn hand_off_to_host(root: &str, c: &Config, s: &mut State) {
    if c.engine != "debug" || !s.compile_issues.is_empty() {
        return;
    }
    match host::schedule(&reload_timer_id(root), 300) {
        Ok(()) => {
            s.reload_pending = true;
        }
        Err(e) => {
            let _ = host::notify_with_actions(
                NotificationLevel::Warning,
                "宿主热重定义未触发",
                &format!("无法调度重定义请求：{e}。"),
                &[NotificationAction::new("重新编译", "compile")],
            );
        }
    }
}

fn compact_reason(reason: &str) -> String {
    let trimmed = reason.trim().replace(['\r', '\n'], " ");
    if trimmed.chars().count() > 120 {
        format!("{}…", trimmed.chars().take(119).collect::<String>())
    } else {
        trimmed
    }
}

/// 编译前记录本次改动涉及的 class ABI 基线：只看待编译源码声明出的主类/嵌套类/局部类，
/// 不扫描整个 target；旧 class 不存在时保留候选路径，编译后据此识别「新增类」。
fn capture_change_baseline(p: &Project, root: &str, c: &Config, s: &mut State) {
    s.abi_before.clear();
    s.abi_candidates.clear();
    let touched: Vec<String> = s.pending.iter().cloned().collect();
    let java_count = distinct_java_files(touched.iter());
    if java_count > MAX_SYNC_FINGERPRINT_READS {
        s.unverified_java = Some(java_count);
        return;
    }
    for path in touched {
        if !path.ends_with(".java") {
            continue;
        }
        let Some(rel) = rel_from_abs(root, &path) else { continue };
        let Some(module) = module_for_path(root, &path, c) else { continue };
        let Some(classes_rel) = module_classes(c, &module) else { continue };
        let fold = windows_fs(root);
        let module_norm = norm_rel(&module);
        let prefix = if module_norm.is_empty() { String::new() } else { format!("{module_norm}/") };
        let Some(rest) = strip_rel_prefix(&rel, &prefix, fold) else { continue };
        let Some(under_src) = strip_rel_prefix(rest, "src/main/java/", fold) else { continue };
        #[cfg(test)]
        note_sync_java_read();
        let Ok(text) = p.read_file(&path) else { continue };
        for class_rel in fast::declared_class_rels(&classes_rel, under_src, &text) {
            let key = norm_rel(&class_rel);
            if key.is_empty() {
                continue;
            }
            if !s.abi_candidates.iter().any(|item| item == &key) {
                s.abi_candidates.push(key.clone());
            }
            if !s.abi_before.contains_key(&key) {
                let value = match p.read_bytes(&key) {
                    Ok(bytes) => match abi::class_abi(&bytes) {
                        Ok(parsed) => parsed.text,
                        Err(_) => "!unparseable".to_owned(),
                    },
                    Err(_) => continue,
                };
                s.abi_before.insert(key, value);
            }
        }
    }
}

struct ChangeReport {
    requires_restart: bool,
    mapper_only: bool,
    had_classes: bool,
    /// 纯 Java 结构变化（无资源混改）。
    pure_java_structural: bool,
    summary: String,
}

/// 仅按源码内容特征识别 MyBatis Mapper XML（忽略 XML 注释），不读取/输出业务内容。
fn looks_like_mapper_xml(text: &str) -> bool {
    let stripped = without_xml_comments(text);
    let Some(index) = stripped.find("<mapper") else { return false; };
    let rest = &stripped[index + "<mapper".len()..];
    rest.starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceKind {
    MapperXml,
    Yaml,
}

struct SyncedResource {
    source_abs: String,
    dest_rel: String,
    text: String,
}

struct ResourceSyncPlan {
    kind: ResourceKind,
    files: Vec<SyncedResource>,
    summary: String,
}

fn safe_relative_segments(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !rel.contains(':')
        && !rel.chars().any(char::is_control)
        && rel.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn has_at_placeholder(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && j - start <= 64 {
                let b = bytes[j];
                if b == b'@' {
                    if j > start { return true; }
                    break;
                }
                if b.is_ascii_whitespace() || b == b'<' || b == b'>' || b == b'"' || b == b'\'' { break; }
                j += 1;
            }
        }
        i += 1;
    }
    false
}

fn extract_placeholders(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while let Some(pos) = text[offset..].find("${") {
        let start = offset + pos;
        let end_rel = text[start + 2..].find('}')?;
        let end = start + 2 + end_rel;
        let inner = &text[start + 2..end];
        if inner.is_empty() || inner.chars().any(|c| c.is_whitespace() || matches!(c, '$' | '{' | '}')) {
            return None;
        }
        out.push(text[start..=end].to_owned());
        offset = end + 1;
    }
    Some(out)
}

/// Maven 构建期变量/环境变量不允许走 YAML 直接同步，避免把未展开变量或错误展开值写入 target。
fn is_maven_placeholder(inner: &str) -> bool {
    let lower = inner.trim().to_ascii_lowercase();
    matches!(lower.as_str(), "basedir" | "revision" | "sha1" | "changelist" | "buildnumber")
        || ["project.", "pom.", "settings.", "env.", "maven.", "java."].iter().any(|prefix| lower.starts_with(prefix))
}

/// 标准无过滤资源允许保留 MyBatis 动态变量 / Spring 运行时变量等非 Maven 占位符，
/// 但源与已有输出的占位符序列必须完全一致；自定义 `@...@`、Maven 变量、
/// 缺失/已展开/顺序不同都回退 Maven，确保不改变 SQL/YAML 内容。
fn placeholders_compatible(source: &str, dest: &str) -> bool {
    if has_at_placeholder(source) || has_at_placeholder(dest) { return false; }
    let Some(source_placeholders) = extract_placeholders(source) else { return false; };
    for placeholder in &source_placeholders {
        let inner = &placeholder[2..placeholder.len() - 1];
        if is_maven_placeholder(inner) { return false; }
    }
    let Some(dest_placeholders) = extract_placeholders(dest) else { return false; };
    source_placeholders == dest_placeholders
}

enum ParentRef {
    None,
    External,
    Local(String),
}

fn pom_parent_relative_path(stripped: &str) -> ParentRef {
    let lower = stripped.to_ascii_lowercase();
    let Some(start) = lower.find("<parent") else { return ParentRef::None; };
    let next = lower[start + "<parent".len()..].chars().next();
    if !matches!(next, Some(c) if c.is_whitespace() || c == '>') { return ParentRef::None; }
    let Some(tag_end) = lower[start..].find('>').map(|i| start + i) else { return ParentRef::None; };
    let Some(end_rel) = lower[tag_end..].find("</parent>") else { return ParentRef::None; };
    let end = tag_end + end_rel;
    let block = &stripped[tag_end + 1..end];
    let lower_block = &lower[tag_end + 1..end];
    let Some(rp_start) = lower_block.find("<relativepath") else {
        return ParentRef::Local("../pom.xml".into());
    };
    let next = lower_block[rp_start + "<relativepath".len()..].chars().next();
    if !matches!(next, Some(c) if c.is_whitespace() || c == '>' || c == '/') { return ParentRef::None; }
    let Some(rp_tag_end) = lower_block[rp_start..].find('>').map(|i| rp_start + i) else { return ParentRef::None; };
    if lower_block[..rp_tag_end].trim_end().ends_with('/') {
        return ParentRef::External;
    }
    let content_start = rp_tag_end + 1;
    let Some(close_rel) = lower_block[content_start..].find("</relativepath>") else { return ParentRef::None; };
    let value = block[content_start..content_start + close_rel].trim();
    if value.is_empty() { return ParentRef::External; }
    ParentRef::Local(value.replace('\\', "/"))
}

/// 相对 POM 所在目录解析父 POM；路径越出项目根时按外部父 POM 处理（不继续追踪）。
fn resolve_parent_pom(pom_rel: &str, parent_rel: &str) -> Option<String> {
    if parent_rel.starts_with('/') || (parent_rel.as_bytes().get(1) == Some(&b':') && parent_rel.as_bytes().get(2) == Some(&b'/')) {
        return None;
    }
    let dir = pom_rel.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
    let mut parts: Vec<&str> = if dir.is_empty() { Vec::new() } else { dir.split('/').collect() };
    for seg in parent_rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => { parts.pop()?; }
            other => parts.push(other),
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

/// 模块或其根/启动 POM（含嵌套中间父 POM）显式声明 resources/filtering/targetPath 时一律回退 Maven；
/// 必需的本地 POM 缺失也回退，不猜过滤规则。
fn pom_declares_filtering(p: &Project, c: &Config, module: &str) -> bool {
    let mut poms = vec!["pom.xml".to_owned()];
    let startup = c.pom.trim().replace('\\', "/");
    if !startup.is_empty() { poms.push(norm_rel(&startup)); }
    if !module.is_empty() { poms.push(norm_rel(&format!("{module}/pom.xml"))); }
    poms.sort();
    poms.dedup();
    let mut seen = BTreeSet::new();
    let mut queue = poms;
    while let Some(pom) = queue.pop() {
        if !seen.insert(pom.clone()) { continue; }
        let Ok(raw) = p.read_file(&pom) else { return true; };
        let stripped = without_xml_comments(&raw);
        let lower = stripped.to_ascii_lowercase();
        if lower.contains("<filtering")
            || lower.contains("<resources")
            || lower.contains("<resource")
            || lower.contains("<targetpath")
        {
            return true;
        }
        if let ParentRef::Local(rel) = pom_parent_relative_path(&stripped) {
            if let Some(parent) = resolve_parent_pom(&pom, &rel) {
                if !seen.contains(&parent) { queue.push(parent); }
            }
        }
    }
    false
}

/// 识别并校验纯资源同步计划：只接受启用模块 resources -> classes 的本地 Mapper XML 或 yaml/yml，
/// <=64 件、无 Java 混合、无占位符/疑似过滤、无缺失或删除；任何不满足都返回 None 回退原流程。
fn plan_resource_sync(p: &Project, root: &str, c: &Config, resources: &[String]) -> Option<ResourceSyncPlan> {
    if resources.is_empty() || resources.len() > MAX_SYNC_FINGERPRINT_READS || !matches!(c.engine.as_str(), "debug" | "echo") {
        return None;
    }
    if c.build_tool != "mvn" { return None; }
    let fold = windows_fs(root);
    let mut seen_keys: BTreeSet<String> = BTreeSet::new();
    let mut kind: Option<ResourceKind> = None;
    let mut files: Vec<SyncedResource> = Vec::new();
    let mut summary_parts: Vec<String> = Vec::new();
    let mut checked_modules: BTreeSet<String> = BTreeSet::new();
    for abs in resources {
        let key = path_key(abs);
        if !seen_keys.insert(key) { continue; }
        let rel = rel_from_abs(root, abs)?;
        let mut best: Option<(&Module, String, String)> = None;
        for m in c.modules.iter().filter(|m| m.enabled) {
            let module = norm_rel(&m.path);
            let prefix = if module.is_empty() { String::new() } else { format!("{module}/") };
            let Some(rest) = strip_rel_prefix(&rel, &prefix, fold) else { continue; };
            let mut matched_res: Option<(String, String)> = None;
            for r in &m.resources {
                let r = norm_rel(r);
                let r_prefix = format!("{}/", r.trim_end_matches('/'));
                if let Some(under) = strip_rel_prefix(rest, &r_prefix, fold) {
                    if safe_relative_segments(under) {
                        matched_res = Some((module.clone(), under.to_owned()));
                        break;
                    }
                }
            }
            if let Some((module, under)) = matched_res {
                if best.as_ref().is_none_or(|(_, _, old_module)| module.len() > old_module.len()) {
                    let classes = m.classes.iter()
                        .find(|p| norm_rel(p).ends_with("target/classes"))
                        .or_else(|| m.classes.first())?;
                    let classes = norm_rel(classes);
                    if !safe_relative_segments(&classes) { continue; }
                    best = Some((m, module, format!("{classes}/{under}")));
                }
            }
        }
        let (m, module, under_classes) = best?;
        if checked_modules.insert(module.clone()) && pom_declares_filtering(p, c, &module) {
            return None;
        }
        let dest_rel = join_rel(&module, &under_classes);
        if !safe_relative_segments(&dest_rel) { return None; }
        if let Ok(stat) = p.stat(abs) {
            if !matches!(stat.kind, openidea_plugin::FileKind::File) { return None; }
        } else {
            return None;
        }
        if let Ok(dest_stat) = p.stat(&dest_rel) {
            if !matches!(dest_stat.kind, openidea_plugin::FileKind::File) { return None; }
        }
        let text = p.read_file(abs).ok()?;
        let lower = abs.replace('\\', "/").to_ascii_lowercase();
        let file_kind = if lower.ends_with(".xml") {
            if !looks_like_mapper_xml(&text) { return None; }
            ResourceKind::MapperXml
        } else if lower.ends_with(".yaml") || lower.ends_with(".yml") {
            ResourceKind::Yaml
        } else {
            return None;
        };
        let dest_text = p.read_file(&dest_rel).ok()?;
        if !placeholders_compatible(&text, &dest_text) { return None; }
        match kind {
            None => kind = Some(file_kind),
            Some(existing) if existing == file_kind => {}
            Some(_) => return None, // 混合类型回退原有 Maven 流程
        }
        let _ = m;
        if summary_parts.len() < 4 {
            summary_parts.push(format!("资源变更 {rel}"));
        }
        files.push(SyncedResource { source_abs: abs.clone(), dest_rel, text });
    }
    if files.is_empty() { return None; }
    let more = if files.len() > summary_parts.len() { format!(" 等 {} 项", files.len()) } else { String::new() };
    Some(ResourceSyncPlan {
        kind: kind?,
        summary: format!("{}{}", summary_parts.join("；"), more),
        files,
    })
}

fn finish_resource_sync(
    p: &Project,
    root: &str,
    c: &Config,
    s: &mut State,
    plan: ResourceSyncPlan,
    elapsed_ms: u64,
    started_at: Option<u64>,
) -> Result<Option<String>, Error> {
    for file in &plan.files {
        p.write_file(&file.dest_rel, &file.text)?;
        let _ = &file.source_abs;
    }
    let count = plan.files.len();
    s.pending_resources.clear();
    s.inflight_pending.clear();
    s.inflight_resources.clear();
    s.inflight_active = false;
    s.compile_requested = false;
    s.compile_started_at = None;
    s.unverified_java = None;
    s.abi_before.clear();
    s.abi_candidates.clear();
    s.last_compile_ok = Some(true);
    s.last_compile_ms = Some(elapsed_ms);
    s.last_compile_at = Some(now());
    let single_mapper = plan.kind == ResourceKind::MapperXml && plan.files.len() == 1;
    s.last_single_file = if single_mapper {
        plan.files.first().map(|file| path_key(&file.source_abs))
    } else {
        None
    };
    s.last_compile_started_at = if single_mapper { started_at } else { None };
    s.last_compiler_diag = None;
    s.last_sync_only = true;
    s.change_seq = s.change_seq.saturating_add(1);
    if tracks_debug_jar(Some(p), root, c) {
        s.jar_stale = true;
        s.compile_seq = s.compile_seq.saturating_add(1);
    }
    let elapsed_text = compile_duration_text(elapsed_ms);
    let (message, status_detail) = match plan.kind {
        ResourceKind::Yaml => {
            s.last_change = Some(format!("YAML 同步（待手动重启生效）：{}", plan.summary));
            s.last_sync_note = Some("待手动重启生效（服务未停止）".into());
            let msg = format!(
                "已同步 YAML 到 target/classes（{count} 个文件，耗时 {elapsed_text}，未启动 Maven）；需手动重启服务生效，服务未停止。"
            );
            (msg.clone(), msg)
        }
        ResourceKind::MapperXml => {
            s.last_change = Some(format!("Mapper XML 同步：{}", plan.summary));
            let auto = match redefined::auto_refresh_mapper(p, root, s.change_seq) {
                Ok(result) => result,
                Err(e) => {
                    host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 自动请求 Mapper 刷新失败：{e}"));
                    redefined::AutoMapperResult {
                        message: format!("未自动刷新 Mapper XML（{e}）；可手动重试。"),
                        requested: false,
                    }
                }
            };
            s.last_sync_note = Some(if auto.requested { "等待刷新回执".into() } else { "未自动刷新（可手动重试）".into() });
            let msg = format!(
                "已同步 Mapper XML 到 target/classes（{count} 个文件，耗时 {elapsed_text}，未启动 Maven）；{}",
                auto.message
            );
            let detail = format!(
                "已同步 Mapper XML（{count} 个文件，耗时 {elapsed_text}，未启动 Maven）；{}",
                auto.message
            );
            (msg, detail)
        }
    };
    if s.pending.is_empty() && s.pending_resources.is_empty() { s.clear_dirty(); }
    persist(root, s)?;
    set_ui_message(root, "info", &message);
    status_window(root, s, &status_detail);
    host::refresh_view("modules");
    Ok(Some(message))
}

/// 编译成功后对比 class ABI 与资源改动：任何结构/资源变化都跳过热更新并提示手动重启。
fn analyze_changes(p: &Project, root: &str, s: &mut State) -> ChangeReport {
    let had_classes = !s.abi_candidates.is_empty();
    let candidates = std::mem::take(&mut s.abi_candidates);
    let mut reasons: Vec<String> = Vec::new();
    let mut has_structural = false;
    for class_path in candidates {
        let new_abi = p.read_bytes(&class_path).ok().and_then(|bytes| abi::class_abi(&bytes).ok());
        let old = s.abi_before.get(&class_path).cloned();
        match (old, new_abi) {
            (None, Some(new)) => {
                has_structural = true;
                reasons.push(format!("新增类 {}", abi::display_name(&new.name)));
            }
            (Some(old), Some(new)) => {
                if old == "!unparseable" {
                    has_structural = true;
                    reasons.push(format!("{} 旧产物无法解析，按结构变更处理", abi::display_name(&new.name)));
                } else if old != new.text {
                    has_structural = true;
                    let detail = abi::describe_changes(&old, &new.text);
                    let detail = if detail.is_empty() {
                        vec!["结构元数据变化".to_owned()]
                    } else {
                        detail
                    };
                    reasons.push(format!("{} 结构变更（{}）", abi::display_name(&new.name), detail.join("、")));
                }
            }
            // 产物缺失或源码未产出 class 交给 diagnose 处理，不在这里重复报结构变更。
            (Some(_), None) | (None, None) => {}
        }
    }
    s.abi_before.clear();
    let resources: Vec<String> = if s.inflight_active {
        s.inflight_resources.iter().cloned().collect()
    } else {
        s.pending_resources.iter().cloned().collect()
    };
    let has_resources = !resources.is_empty();
    if s.inflight_active {
        s.inflight_resources.clear();
        s.inflight_active = false;
    } else {
        s.pending_resources.clear();
    }
    let mut all_mapper = !resources.is_empty();
    for abs in resources {
        let Some(rel) = rel_from_abs(root, &abs) else {
            all_mapper = false;
            continue;
        };
        reasons.push(format!("资源变更 {rel}"));
        let is_mapper = rel.ends_with(".xml")
            && p.read_file(&abs).ok().is_some_and(|text| looks_like_mapper_xml(&text));
        if !is_mapper {
            all_mapper = false;
        }
    }
    if reasons.is_empty() {
        s.last_change = if had_classes { Some("仅方法体变更".into()) } else { None };
        return ChangeReport { requires_restart: false, mapper_only: false, had_classes, pure_java_structural: false, summary: String::new() };
    }
    let summary = if reasons.len() > 4 {
        format!("{} 等 {} 项", reasons[..3].join("；"), reasons.len())
    } else {
        reasons.join("；")
    };
    let mapper_only = !has_structural && all_mapper;
    s.last_change = Some(if mapper_only {
        format!("Mapper XML 变更：{summary}")
    } else {
        format!("结构/资源变更需重启：{summary}")
    });
    ChangeReport { requires_restart: true, mapper_only, had_classes, pure_java_structural: has_structural && !has_resources, summary }
}

fn handle_structural_change(root: &str, s: &mut State, summary: &str, ctx_matches: bool) -> String {
    let reason = compact_reason(summary);
    let msg = format!("检测到结构/资源变更（{reason}），已跳过热更新；服务未停止，请手动重启后重试。");
    set_ui_message(root, "info", &msg);
    status_window(root, s, &msg);
    notify_target(root, ctx_matches, NotificationLevel::Warning, "结构变更未热更新", &msg, &[NotificationAction::new("重新编译", "compile")]);
    host::refresh_view("modules");
    msg
}

/// Echo Agent 在 JBR 增强重定义下自行处理纯 Java 结构变化；这里只给中性提示，不等同成功也不提示重启。
fn handle_agent_structural_change(root: &str, s: &mut State) -> String {
    let msg = "结构变更，以 Agent 回执为准";
    s.last_change = Some(msg.into());
    set_ui_message(root, "info", msg);
    status_window(root, s, msg);
    host::refresh_view("modules");
    msg.to_owned()
}

/// 与实际启动参数一致地判断 JBR 增强重定义是否启用。
fn jbr_enhanced_redefinition(root: &str, c: &Config) -> bool {
    super::is_jbr_java(&super::java_program(root))
        && crate::compose_jvm_args(root, c)
            .iter()
            .any(|arg| arg.trim() == "-XX:+AllowEnhancedClassRedefinition")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandoffKind {
    MapperRefresh,
    StructuralSkipped,
    AgentStructural,
}

struct HandoffOutcome {
    message: String,
    kind: HandoffKind,
}

/// 编译成功后的统一出口：结构/资源变更跳过宿主热更新并提示手动重启，否则按原逻辑交接重定义。
fn handoff_or_restart(p: Option<&Project>, root: &str, c: &Config, s: &mut State, ctx_matches: bool) -> Option<HandoffOutcome> {
    let report = match p {
        Some(p) => analyze_changes(p, root, s),
        None => {
            s.abi_before.clear();
            s.abi_candidates.clear();
            s.pending_resources.clear();
            s.inflight_resources.clear();
            s.inflight_pending.clear();
            s.inflight_active = false;
            ChangeReport { requires_restart: false, mapper_only: false, had_classes: false, pure_java_structural: false, summary: String::new() }
        }
    };
    if report.requires_restart {
        if report.mapper_only && matches!(c.engine.as_str(), "debug" | "echo") {
            let auto = match p {
                Some(p) => match redefined::auto_refresh_mapper(p, root, s.change_seq) {
                    Ok(result) => result,
                    Err(e) => {
                        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 自动请求 Mapper 刷新失败：{e}"));
                        redefined::AutoMapperResult {
                            message: format!("未自动刷新 Mapper XML（{e}）；可手动重试。"),
                            requested: false,
                        }
                    }
                },
                None => redefined::AutoMapperResult {
                    message: "无 Agent，未自动刷新 Mapper XML；可稍后手动重试。".into(),
                    requested: false,
                },
            };
            let msg = format!("检测到 Mapper XML 变更（{}），服务未停止；{}", report.summary, auto.message);
            s.last_change = Some(format!(
                "Mapper XML 变更{}：{}",
                if auto.requested { "（已请求刷新，等待回执）" } else { "（未自动刷新，可手动重试）" },
                report.summary
            ));
            set_ui_message(root, "info", &msg);
            status_window(root, s, &msg);
            host::refresh_view("modules");
            // 与 Java 方法体混改时仍按原规则把类重定义交接给宿主，Mapper 刷新不吞掉 Java 更新。
            if report.had_classes && ctx_matches {
                hand_off_to_host(root, c, s);
            }
            return Some(HandoffOutcome { message: msg, kind: HandoffKind::MapperRefresh });
        }
        if report.pure_java_structural
            && c.engine == "echo"
            && s.app_running.is_some()
            && jbr_enhanced_redefinition(root, c)
        {
            let msg = handle_agent_structural_change(root, s);
            return Some(HandoffOutcome { message: msg, kind: HandoffKind::AgentStructural });
        }
        let msg = handle_structural_change(root, s, &report.summary, ctx_matches);
        return Some(HandoffOutcome { message: msg, kind: HandoffKind::StructuralSkipped });
    }
    if ctx_matches {
        hand_off_to_host(root, c, s);
    }
    None
}

/// 宿主类重定义失败时只提示简短原因，绝不停止服务或自动重启；保留运行实例供后续重试。
pub(super) fn reload_failed(root: &str, reason: &str) -> Result<Option<String>, Error> {
    let Some(c) = load(root)? else { return Ok(None); };
    if !c.enabled {
        return Ok(None);
    }
    let mut s = read(root)?;
    let reason_text = compact_reason(reason);
    let msg = format!("热更新失败（{reason_text}）；服务未停止，修复后重新编译或手动重启后重试。");
    set_ui_message(root, "error", &msg);
    status_window(root, &s, &msg);
    s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
    persist(root, &s)?;
    Ok(Some(msg))
}

/// Echo Agent 状态文件显示结构变更（restart_required / pending_restart）时只提示，不停止服务。
fn handle_agent_status(p: &Project, root: &str, c: &Config, path: &str) -> Result<(), Error> {
    if !c.enabled {
        return Ok(());
    }
    let norm = path.replace('\\', "/");
    let is_status = norm == ".echo-agent/status.json"
        || rel_from_abs(root, path).is_some_and(|rel| rel.eq_ignore_ascii_case(".echo-agent/status.json"));
    if !is_status {
        return Ok(());
    }
    let Ok(text) = p.read_file(".echo-agent/status.json") else { return Ok(()); };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else { return Ok(()); };
    let state = value.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let pending_restart = value.get("pending_restart").and_then(|v| v.as_bool()).unwrap_or(false);
    if state != "restart_required" && !pending_restart {
        return Ok(());
    }
    // refresh-only 只做 Spring/MyBatis XML 刷新，不会重定义 Java 类：
    // 手动刷新产生的 restart_required/pending_restart（旧 Agent 对 jar 内 XML 的误报、复杂 XML 或失败）
    // 一律不触发自动停服；panel 只提示手动重启。真正 Java 结构变化在 reload 模式/reload_failed 路径处理。
    let mode = value.get("mode").and_then(|v| v.as_str()).unwrap_or("");
    let class = value.get("class").and_then(|v| v.as_str()).unwrap_or("");
    let request_target = value.get("request_target").and_then(|v| v.as_str()).unwrap_or("");
    let request_seq = value.get("request_seq").and_then(|v| v.as_u64()).unwrap_or(0);
    if mode.eq_ignore_ascii_case("refresh-only") || class == "spring"
        || request_seq > 0 || !request_target.trim().is_empty()
    {
        return Ok(());
    }
    let updated = value.get("updated_at").and_then(|v| v.as_u64()).unwrap_or(0);
    let message = value.get("message").and_then(|v| v.as_str()).unwrap_or("结构变更不支持热更新");
    let mut s = read(root)?;
    if updated > 0 && s.last_agent_restart_at == Some(updated) {
        return Ok(());
    }
    if updated > 0 {
        s.last_agent_restart_at = Some(updated);
    }
    s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
    persist(root, &s)?;
    let reason_text = compact_reason(message);
    let msg = format!("Agent 报告需要重启服务（{reason_text}）；服务未停止，请手动重启后重试。");
    set_ui_message(root, "warn", &msg);
    status_window(root, &s, &msg);
    let matches = host::invoking_project().and_then(|p| p.root().ok()).is_some_and(|r| same_root(&r, root));
    notify_target(root, matches, NotificationLevel::Warning, "需要重启服务", &msg, &[NotificationAction::new("重新编译", "compile")]);
    Ok(())
}

/// 当前运行方式实际启动的 JAR（仅 debug 引擎的受管/项目内 target JAR）。
fn launch_jar_rel(p: &Project, root: &str, c: &Config) -> Option<String> {
    if let Some(rel) = managed_java_jar(p, root, c) {
        return Some(rel);
    }
    if uses_debug_jar(c) {
        let app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
        return debug_launch_jar(p, app);
    }
    None
}

/// 运行服务启动时核对实际启动的 JAR 是否落后于最近一次成功编译，避免旧 JAR 静默运行。
fn check_running_stale_jar(p: Option<&Project>, root: &str, c: &Config, s: &mut State) -> Option<String> {
    let p = p?;
    if matches!(
        super::launch_mode(p, root, c),
        Ok(super::LaunchMode::Exploded { .. }) | Ok(super::LaunchMode::NeedsDeps { .. })
    ) {
        return None;
    }
    let rel = launch_jar_rel(p, root, c)?;
    let jar_at = p.stat(&rel).ok().and_then(|meta| meta.modified);
    let stale_by_time = matches!((jar_at, s.last_compile_at), (Some(jar), Some(compile)) if compile > jar);
    if !s.jar_stale && !stale_by_time {
        return None;
    }
    s.jar_stale = true;
    Some(format!(
        "运行中的服务来自旧 JAR（{}），不包含最近一次编译（{}）的代码；热重定义不会带有新改动，停止后会自动重新打 JAR，也可重新运行服务。",
        rel,
        compile_time_text(s.last_compile_at)
    ))
}

/// 是否需要重新打包：状态标记、缺 jar，或 maven-boot 的 jar 比 pom 旧。
/// launch=java 只处理项目内 Maven 模块 target 下的可打包 JAR，且只读 stat/exists，不读取大 JAR 内容。
fn needs_package(p: &Project, root: &str, c: &Config, s: &State) -> bool {
    if uses_debug_jar(c) {
        if s.jar_stale {
            return true;
        }
        let app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
        let Some(jar) = find_fat_jar(p, app, root) else {
            return true;
        };
        let jar_at = p.stat(&jar).ok().and_then(|m| m.modified);
        let pom = relative(&c.pom).unwrap_or_else(|_| c.pom.clone());
        let pom_at = p.stat(&pom).ok().and_then(|m| m.modified);
        matches!((jar_at, pom_at), (Some(j), Some(pm)) if pm > j)
    } else if let Some(rel) = managed_java_jar(p, root, c) {
        s.jar_stale || !p.exists(&rel).unwrap_or(false)
    } else {
        false
    }
}

/// 启动一次后台 Fat Jar 打包。运行中的 app 期间不打包：旧 JVM 可能占用 jar，
/// 而且此时变更由宿主热重定义 + Echo Spring 刷新处理，停服后再补打最新 jar。
fn start_package(p: &Project, root: &str, c: &Config, s: &mut State, chain_start: bool) -> Result<bool, Error> {
    if !uses_managed_debug_jar(p, root, c) || s.package_running.is_some() || s.app_running.is_some() || !needs_package(p, root, c, s) {
        return Ok(false);
    }
    let found = match exploded::startup_module(c) {
        Some(module) => diagnose(p, root, c, Some(&[module]))?,
        None => Vec::new(),
    };
    if !found.is_empty() {
        s.compile_issues = found.clone();
        s.last_compile_ok = Some(false);
        s.last_compile_ms = None;
        persist(root, s)?;
        let msg = format!("打包前检查发现编译产物异常：{}；已拦截打包，请点击「一键修复」。", issue_summary(&found));
        set_ui_message(root, "error", &msg);
        status_window(root, s, &msg);
        host::refresh_view("modules");
        return Err(msg.into());
    }
    let id = host::start_run("package", &[], false)?;
    s.package_running = Some(id);
    s.package_seq = Some(s.compile_seq);
    s.mark_tracked();
    if chain_start {
        s.start_after_package = true;
    }
    persist(root, s)?;
    status_window(root, s, "Fat Jar 正在后台重打（完成后调试启动才会用上新代码）");
    set_ui_message(root, "info", "Fat Jar 正在后台重打；完成后可启动调试服务。");
    host::refresh_view("modules");
    Ok(true)
}

/// 插件面板「运行服务」启动前调用：若 fat jar 过期或缺失，先自动打包，
/// 打包成功后自动启动 app。宿主右上角绿色调试按钮不经过这里，由编译后
/// 的后台自动打包与停服补打兜底。
pub(super) fn prepare_debug_launch(p: &Project, root: &str, c: &Config) -> Result<Option<String>, Error> {
    if !uses_managed_debug_jar(p, root, c) {
        return Ok(None);
    }
    let mut s = read(root)?;
    if s.app_running.is_some() {
        return Ok(Some("调试服务正在运行；改代码会自动热重定义，停止后才会重打 Fat Jar。".into()));
    }
    if s.package_running.is_some() {
        // 后台已在打包时用户又点了「运行服务」：补记启动意图，避免包打完后不启动。
        if !s.start_after_package {
            s.start_after_package = true;
            persist(root, &s)?;
        }
        return Ok(Some("Fat Jar 正在重新打包，完成后会自动启动。".into()));
    }
    if start_package(p, root, c, &mut s, true)? {
        return Ok(Some("Fat Jar 已过期或缺失，正在自动重打；完成后会自动启动。".into()));
    }
    Ok(None)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// 所有实际 app 入口都按引擎传 debug：Debug 引擎必须请求 Java 调试器，其他引擎不调试。
fn app_debug(c: &Config) -> bool {
    c.engine == "debug"
}

/// 与 lib.rs configs() 的实际 app 启动程序保持一致，供运行配置错误提示区分 JBR 别名与普通 Java。
fn app_start_program(root: &str, c: &Config) -> String {
    if c.engine == "hotswap" { return hotswap::PROGRAM.to_owned(); }
    if c.engine == "debug" && c.launch == "maven-boot" {
        let exploded_ready = project_for_root(root).is_some_and(|p| matches!(
            super::launch_mode(&p, root, c),
            Ok(super::LaunchMode::Exploded { .. }) | Ok(super::LaunchMode::NeedsDeps { .. })
        ));
        if !exploded_ready {
            let module_app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
            if debug_expected_or_existing_jar(root, module_app).is_none() {
                return "mvn".to_owned();
            }
        }
    }
    host_program(root)
}

/// Debug 引擎请求 Java 调试器失败时明确提示且绝不静默降级为普通运行。
fn app_start_error(root: &str, c: &Config, prefix: &str, error: &Error) -> String {
    let error_text = error.to_string();
    let hint = run_start_error_hint(&error_text, &app_start_program(root, c));
    let detail = if hint.is_empty() { error_text } else { hint.to_owned() };
    if c.engine == "debug" {
        format!("{prefix}：{detail}；未请求到 Java 调试器，未降级为普通运行，服务未启动，可修复后重试。")
    } else {
        format!("{prefix}：{detail}")
    }
}

fn is_java_program(program: &str) -> bool {
    let norm = program.trim().replace('\\', "/").to_ascii_lowercase();
    matches!(norm.rsplit('/').next().unwrap_or(""), "java" | "java.exe")
}

/// 宿主报 no owned run configuration 时按实际启动程序给出简短中文提示；原英文只写入日志，UI不重复。
pub(super) fn run_start_error_hint(error: &str, program: &str) -> &'static str {
    if !error.to_ascii_lowercase().contains("no owned run configuration") {
        return "";
    }
    host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 宿主运行配置启动失败原错误：{error}"));
    if program == hotswap::PROGRAM {
        "未找到运行配置。请刷新配置并检查 hotswap-java 授权。"
    } else if is_java_program(program) {
        "未找到运行配置。请刷新配置并检查 Java 授权。"
    } else {
        "未找到运行配置。请刷新配置。"
    }
}

pub(super) fn reset(root: &str) -> Result<(), Error> {
    fast::clear(root);
    invalidate_reactor_cache(root);
    scoped_delete(AUTO_PREFIX, root)?;
    status_window(root, &State::default(), "项目配置已重置");
    Ok(())
}

/// 手动重新同步入口：只清理无法再向宿主确认的本地请求占位/忙态并重读状态文件，
/// 不猜测进程是否结束，也绝不调用 `host::stop_run` 终止正在运行的服务/编译。
pub(super) fn resync(root: &str) -> Result<String, Error> {
    let mut s = read(root)?;
    let had_busy = s.pending_run.is_some() || s.compile_requested || s.running.is_some()
        || s.package_running.is_some() || s.app_running.is_some();
    s.pending_run = None;
    s.compile_requested = false;
    s.running = None;
    s.repair_modules.clear();
    s.repair_clean = false;
    s.package_running = None;
    s.package_seq = None;
    s.app_running = None;
    s.start_after_package = false;
    s.deps_running = None;
    s.deps_key = None;
    s.deps_start_after = false;
        s.deps_main_class = None;
        s.javac_files.clear();
        s.javac_module = None;
        s.compile_baseline.clear();
        s.force_maven_compile = false;
        s.unverified_java = None;
        s.abi_before.clear();
        s.abi_candidates.clear();
        s.pending_resources.clear();
        s.inflight_pending.clear();
        s.inflight_resources.clear();
        s.inflight_active = false;
        s.last_agent_restart_at = None;
    s.clear_dirty();
    s.tracked_by = None;
    persist(root, &s)?;
    status_window(root, &s, "已重新同步本地状态（未停止任何进程）");
    let message = if had_busy {
        "已重新同步：已清除本地卡住的请求/忙态；未停止正在运行的进程，如 Run 窗口仍有任务请手动确认。"
    } else {
        "状态已重新同步；未停止任何进程。"
    };
    set_ui_message(root, "info", message);
    host::refresh_view("modules");
    Ok(message.into())
}

pub(super) fn view_status(root: &str) -> Result<String, Error> {
    let s = read(root)?;
    if stale_tracking(&s) {
        return Ok("上次状态未确认 · 请点「重新同步」".into());
    }
    let state = if s.pending_run.is_some() { "运行请求中" }
        else if s.app_running.is_some() { "运行中" }
        else if s.package_running.is_some() { "打包中" }
        else if s.running.is_some() || s.compile_requested { "编译中" }
        else if s.enabled { "自动编译已开启" }
        else { "自动编译已暂停" };
    let last = if let Some(count) = s.unverified_java {
        format!("上次批量编译（{count} 个 Java）未逐项核验产物，请手动「检查编译产物」")
    } else {
        match (s.last_compile_ok, s.last_compile_at) {
            (Some(false), _) => "上次编译失败，可重试".to_owned(),
            (_, Some(t)) => match s.last_compile_ms {
                Some(ms) if s.last_sync_only => format!("上次同步完成：{}（耗时 {}，未启动 Maven）", compile_time_text(Some(t)), compile_duration_text(ms)),
                Some(ms) => format!("上次编译完成：{}（耗时 {}）", compile_time_text(Some(t)), compile_duration_text(ms)),
                None if s.last_sync_only => format!("上次同步完成：{}（未启动 Maven）", compile_time_text(Some(t))),
                None => format!("上次编译完成：{}", compile_time_text(Some(t))),
            },
            _ => "暂无成功记录".to_owned(),
        }
    };
    let effect = if s.last_compile_ok == Some(true) {
        if let Some((label, total)) = matched_effect(root, &s) {
            match total {
                Some(ms) => format!(" · {label}（变更到回执 {ms}ms）"),
                None => format!(" · {label}"),
            }
        } else if let Some(note) = s.last_sync_only.then(|| s.last_sync_note.as_deref()).flatten() {
            format!(" · {note}")
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let run = match (s.last_run_ok, s.last_run_exit) {
        (Some(true), _) => " · 上次运行已结束",
        (Some(false), Some(RunExit::Code(code))) => return Ok(format!("{state} · {last} · 启动失败（退出码 {code}），可重试")),
        (Some(false), Some(RunExit::Unknown)) => return Ok(format!("{state} · {last} · 启动失败（退出码未知），可重试")),
        (Some(false), _) => " · 上次运行失败，可重试",
        (None, _) => "",
    };
    Ok(format!("{state} · {last}{effect}{run}"))
}

fn read(root: &str) -> Result<State, Error> {
    let Some(json) = scoped_get(AUTO_PREFIX, root)? else { return Ok(State::default()); };
    let mut state: State = serde_json::from_str(&json).map_err(|e| Error::Failed(e.to_string()))?;
    // Older versions persisted the default-off state, so that value cannot
    // distinguish a deliberate pause from a project that was never enabled.
    state.enabled = state.manual_override.unwrap_or(true);
    Ok(state)
}

fn persist(root: &str, s: &State) -> Result<(), Error> {
    let mut out = s.clone();
    if !out.has_transient() { out.tracked_by = None; }
    scoped_set(AUTO_PREFIX, root, &serde_json::to_string(&out).map_err(|e| e.to_string())?)
}

fn norm_rel(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches("//?/").trim_matches('/').to_owned()
}

fn join_rel(a: &str, b: &str) -> String {
    let a = norm_rel(a);
    let b = norm_rel(b);
    if a.is_empty() { b } else if b.is_empty() { a } else { format!("{a}/{b}") }
}

fn strip_rel_prefix<'a>(path: &'a str, prefix: &str, fold: bool) -> Option<&'a str> {
    if prefix.is_empty() { return Some(path); }
    if let Some(rest) = path.strip_prefix(prefix) { return Some(rest); }
    if fold {
        let path_lower = path.to_ascii_lowercase();
        let prefix_lower = prefix.to_ascii_lowercase();
        if path_lower.starts_with(&prefix_lower) {
            return Some(&path[prefix.len()..]);
        }
    }
    None
}

fn strip_rel_prefix_either<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    strip_rel_prefix(path, prefix, true)
}

fn rel_from_abs(root: &str, path: &str) -> Option<String> {
    let clean = |raw: &str| {
        let mut s = raw.trim().replace('\\', "/");
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("//?/unc/") {
            s = format!("//{}", &s[8..]);
        } else if lower.starts_with("//?/") || lower.starts_with("//./") {
            s = s[4..].to_owned();
        }
        s
    };
    let root = clean(root);
    let path = clean(path);
    let fold = windows_fs(&root) || windows_fs(&path);
    let root_trim = root.trim_end_matches('/');
    let prefix = format!("{root_trim}/");
    if fold {
        let prefix_lower = prefix.to_ascii_lowercase();
        if !path.to_ascii_lowercase().starts_with(&prefix_lower) { return None; }
        Some(path[prefix.len()..].trim_matches('/').to_owned())
    } else {
        path.strip_prefix(&prefix).map(|s| s.trim_matches('/').to_owned())
    }
}

/// 配置里启用的 Maven 模块（按模块路径排序，避免状态顺序漂移）。
fn maven_modules<'a>(c: &'a Config) -> Vec<&'a Module> {
    if c.build_tool != "mvn" { return Vec::new(); }
    let mut list: Vec<&Module> = c.modules.iter().filter(|m| m.enabled).collect();
    list.sort_by(|a, b| a.path.cmp(&b.path));
    list
}

fn module_classes(c: &Config, module_path: &str) -> Option<String> {
    let m = c.modules.iter().find(|m| m.enabled && m.path == module_path)?;
    let cls = m.classes.iter()
        .find(|p| norm_rel(p).ends_with("target/classes"))
        .or_else(|| m.classes.first())?;
    Some(join_rel(&m.path, cls))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReactorCache {
    config_key: String,
    reactor: Option<Vec<String>>,
}

fn reactor_config_key(c: &Config) -> String {
    serde_json::to_string(c).unwrap_or_default()
}

/// 从项目根 `pom.xml` 递归收集实际参与 Maven reactor 的模块目录（忽略 XML 注释），
/// 仅用于冷缓存重建或显式手动检查；热路径不逐个读取 POM。
fn compute_reactor_modules(p: &Project) -> Option<BTreeSet<String>> {
    let root_pom = match p.read_file("pom.xml") {
        Ok(text) => text,
        Err(_) => return None,
    };
    let mut reactor = BTreeSet::new();
    reactor.insert(String::new());
    let mut seen = BTreeSet::new();
    let mut queue: Vec<String> = vec![String::new()];
    let mut root_text = Some(root_pom);
    while let Some(dir) = queue.pop() {
        if !seen.insert(dir.clone()) { continue; }
        let path = if dir.is_empty() { "pom.xml".to_owned() } else { format!("{dir}/pom.xml") };
        let text = match root_text.take() {
            Some(text) => text,
            None => match p.read_file(&path) {
                Ok(text) => text,
                Err(_) => continue,
            },
        };
        let stripped = without_xml_comments(&text);
        let mut rest = stripped.as_str();
        while let Some(start) = rest.find("<module>") {
            let after = &rest[start + "<module>".len()..];
            let Some(end) = after.find("</module>") else { break; };
            let value = after[..end].trim().replace('\\', "/");
            rest = &after[end + "</module>".len()..];
            if value.is_empty() { continue; }
            let rel = norm_rel(&if dir.is_empty() { value } else { join_rel(&dir, &value) });
            if rel.is_empty() || rel.split('/').any(|s| s == "..") { continue; }
            reactor.insert(rel.clone());
            if !seen.contains(&rel) { queue.push(rel); }
        }
    }
    Some(reactor)
}

fn store_reactor_cache(root: &str, c: &Config, reactor: Option<BTreeSet<String>>) {
    let cache = ReactorCache {
        config_key: reactor_config_key(c),
        reactor: reactor.as_ref().map(|set| set.iter().cloned().collect()),
    };
    if let Ok(json) = serde_json::to_string(&cache) {
        let _ = scoped_set(REACTOR_PREFIX, root, &json);
    }
}

/// 文件级诊断复用按项目隔离的 reactor 缓存；pom 增删改、配置变化或项目关闭后失效。
fn reactor_modules_cached(p: &Project, root: &str, c: &Config) -> Option<BTreeSet<String>> {
    let key = reactor_config_key(c);
    if let Ok(Some(raw)) = scoped_get(REACTOR_PREFIX, root) {
        if let Ok(cache) = serde_json::from_str::<ReactorCache>(&raw) {
            if cache.config_key == key {
                return cache.reactor.map(|list| list.into_iter().collect());
            }
        }
    }
    let reactor = compute_reactor_modules(p);
    store_reactor_cache(root, c, reactor.clone());
    reactor
}

/// 手动检查/修复等显式入口始终重新读取最新 pom，并刷新缓存。
fn reactor_modules_fresh(p: &Project, root: &str, c: &Config) -> Option<BTreeSet<String>> {
    let reactor = compute_reactor_modules(p);
    store_reactor_cache(root, c, reactor.clone());
    reactor
}

pub(super) fn invalidate_reactor_cache(root: &str) {
    let _ = scoped_delete(REACTOR_PREFIX, root);
}

/// 插件激活/项目重开时丢弃所有项目的 reactor 缓存，避免沿用旧插件实例或旧项目会话缓存。
pub(super) fn clear_reactor_caches() {
    if let Ok(keys) = host::storage::keys(REACTOR_PREFIX) {
        for key in keys {
            let _ = host::storage::delete(&key);
        }
    }
}

fn in_reactor(reactor: Option<&BTreeSet<String>>, module_path: &str, fold: bool) -> bool {
    let Some(modules) = reactor else { return true; };
    let module = norm_rel(module_path);
    if fold {
        modules.iter().any(|entry| entry.eq_ignore_ascii_case(&module))
    } else {
        modules.contains(&module)
    }
}

fn module_java_sources(p: &Project, root: &str, module_path: &str) -> Result<Vec<String>, Error> {
    let module = norm_rel(module_path);
    let prefix = if module.is_empty() { String::new() } else { format!("{module}/") };
    let glob = format!("{prefix}src/main/java/**/*.java");
    let fold = windows_fs(root);
    let mut sources: Vec<String> = p.find_files(&glob, 5000)?
        .into_iter()
        .filter_map(|abs| rel_from_abs(root, &abs))
        .filter(|rel| {
            strip_rel_prefix(rel, &prefix, fold).is_some_and(|rest| {
                let rest = if fold { rest.to_ascii_lowercase() } else { rest.to_owned() };
                rest.starts_with("src/main/java/")
            })
        })
        .collect();
    sources.sort();
    sources.dedup();
    Ok(sources)
}

struct SourceClassInfo {
    source: String,
    path_package: String,
    declared_package: Option<String>,
    old_class: String,
    new_class: Option<String>,
}

fn module_source_info(p: &Project, module_path: &str, classes_rel: &str, source_rel: &str) -> Option<SourceClassInfo> {
    let module = norm_rel(module_path);
    let prefix = if module.is_empty() { String::new() } else { format!("{module}/") };
    let under_module = strip_rel_prefix_either(source_rel, &prefix)?;
    let under_src = strip_rel_prefix_either(under_module, "src/main/java/")?;
    let stem_path = under_src.strip_suffix(".java")?;
    let file_name = stem_path.rsplit('/').next()?;
    let dir = stem_path.strip_suffix(file_name)?.trim_matches('/');
    let path_package = if dir.is_empty() { String::new() } else { dir.replace('/', ".") };
    let old_class = fast::path_class_rel(classes_rel, under_src)?;
    let text = p.read_file(source_rel).ok();
    let (declared_package, new_class) = match text.as_deref() {
        Some(src) if fast::has_java_code(src) => match fast::declared_package(src) {
            fast::PackageDecl::Known(package) => {
                let new_class = fast::declared_class_rel(classes_rel, under_src, src);
                (Some(package), new_class)
            }
            _ => (None, None),
        },
        _ => (None, None),
    };
    Some(SourceClassInfo { source: source_rel.to_owned(), path_package, declared_package, old_class, new_class })
}

/// Windows 路径（盘符或 UNC）由文件系统按大小写不敏感解析；POSIX 路径逐字节区分。
/// 这里只看路径所属平台的语义，不用 `p.exists(new)` 判定两个槽位是否独立。
fn same_artifact_slot(root: &str, a: &str, b: &str) -> bool {
    let windows = windows_fs(root);
    if windows { a.eq_ignore_ascii_case(b) } else { a == b }
}

fn missing_class_reason(new_class: &str) -> String {
    format!("classes 缺少源码声明路径对应的 class：{new_class}")
}

/// 仅在增量诊断疑似同名迁包冲突时，才查找同模块同名的其他源码是否合法声明旧包路径。
fn has_legitimate_same_name_declaration(
    p: &Project,
    root: &str,
    module_path: &str,
    stem: &str,
    path_package: &str,
    current_source: &str,
) -> Result<bool, Error> {
    let module = norm_rel(module_path);
    let prefix = if module.is_empty() { String::new() } else { format!("{module}/") };
    let fold = windows_fs(root);
    let glob = format!("{prefix}src/main/java/**/{stem}.java");
    let candidates = match p.find_files(&glob, 500) {
        Ok(list) => list,
        Err(Error::NotFound(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    for candidate in candidates {
        let Some(rel) = rel_from_abs(root, &candidate) else { continue; };
        if rel == current_source || (fold && rel.eq_ignore_ascii_case(current_source)) { continue; }
        let Some(rest) = strip_rel_prefix(&rel, &prefix, fold) else { continue; };
        let rest_cmp = if fold { rest.to_ascii_lowercase() } else { rest.to_owned() };
        if !rest_cmp.starts_with("src/main/java/") { continue; }
        let file_stem = rest.rsplit('/').next().unwrap_or("").strip_suffix(".java").unwrap_or("");
        let stem_matches = if fold { file_stem.eq_ignore_ascii_case(stem) } else { file_stem == stem };
        if !stem_matches { continue; }
        let Ok(text) = p.read_file(&rel) else { continue; };
        if !fast::has_java_code(&text) { continue; }
        if let fast::PackageDecl::Known(package) = fast::declared_package(&text) {
            if package == path_package { return Ok(true); }
        }
    }
    Ok(false)
}

fn evaluate_source_infos(
    p: &Project,
    root: &str,
    module: &str,
    classes_rel: &str,
    infos: &[SourceClassInfo],
    targeted: bool,
) -> Result<Vec<CompileIssue>, Error> {
    let mut declared_legit: BTreeSet<(String, String)> = BTreeSet::new();
    for info in infos {
        if let Some(package) = &info.declared_package {
            let stem = info.source.rsplit('/').next().unwrap_or("").trim_end_matches(".java").to_owned();
            declared_legit.insert((stem, package.clone()));
        }
    }
    let mut stale: Vec<(String, String, String, String)> = Vec::new();
    let mut missing_declared: Vec<String> = Vec::new();
    let mut any_class = false;
    for info in infos {
        let old_exists = p.exists(&info.old_class)?;
        let new_exists = match &info.new_class {
            Some(class) => p.exists(class)?,
            None => false,
        };
        if old_exists || new_exists { any_class = true; }
        if let (Some(package), Some(new_class)) = (&info.declared_package, &info.new_class) {
            let same_slot = same_artifact_slot(root, &info.old_class, new_class);
            // 在 Windows 上，旧路径若仅与声明路径大小写不同，exists 会命中同一个文件；
            // 这不是残留，也不能据此触发清理 target。
            let mut stale_this = false;
            if package != &info.path_package && !same_slot && old_exists {
                let stem = info.source.rsplit('/').next().unwrap_or("").trim_end_matches(".java").to_owned();
                if !declared_legit.contains(&(stem.clone(), info.path_package.clone())) {
                    if !has_legitimate_same_name_declaration(
                        p, root, module, &stem, &info.path_package, &info.source,
                    )? {
                        stale_this = true;
                        stale.push((info.old_class.clone(), new_class.clone(), info.source.clone(), package.clone()));
                    }
                }
            }
            if !new_exists && !(old_exists && (same_slot || stale_this)) {
                missing_declared.push(new_class.clone());
            }
        }
    }
    stale.sort_by(|a, b| a.0.cmp(&b.0));
    let mut issues: Vec<CompileIssue> = stale.into_iter().map(|(old_class, new_class, source, package)| {
        let pkg_text = if package.is_empty() { "（无包声明）".to_owned() } else { format!("package {package}") };
        CompileIssue {
            module: module.to_owned(),
            classes: classes_rel.to_owned(),
            reason: format!("同名迁包残留：旧产物 {old_class} 与新声明路径 {new_class} 不一致（{source} 声明 {pkg_text}）"),
            stale_old: Some(old_class),
            stale_new: Some(new_class),
        }
    }).collect();
    if !issues.is_empty() {
        return Ok(issues);
    }
    if !targeted && !any_class {
        return Ok(vec![CompileIssue {
            module: module.to_owned(),
            classes: classes_rel.to_owned(),
            reason: "classes 无 class 文件（仅资源或空）".into(),
            stale_old: None,
            stale_new: None,
        }]);
    }
    missing_declared.sort();
    missing_declared.dedup();
    for new_class in missing_declared {
        issues.push(CompileIssue {
            module: module.to_owned(),
            classes: classes_rel.to_owned(),
            reason: missing_class_reason(&new_class),
            stale_old: None,
            stale_new: None,
        });
    }
    if !issues.is_empty() {
        return Ok(issues);
    }
    if !any_class {
        if targeted {
            return Ok(Vec::new());
        }
        return Ok(vec![CompileIssue {
            module: module.to_owned(),
            classes: classes_rel.to_owned(),
            reason: "classes 无 class 文件（仅资源或空）".into(),
            stale_old: None,
            stale_new: None,
        }]);
    }
    Ok(Vec::new())
}

fn diagnose_module_in(
    p: &Project,
    root: &str,
    c: &Config,
    module_path: &str,
    reactor: Option<&BTreeSet<String>>,
) -> Result<Vec<CompileIssue>, Error> {
    if c.build_tool != "mvn" { return Ok(Vec::new()); }
    if !in_reactor(reactor, module_path, windows_fs(root)) { return Ok(Vec::new()); }
    let Some(m) = c.modules.iter().find(|m| m.enabled && m.path == module_path) else {
        return Ok(Vec::new());
    };
    let Some(classes_rel) = module_classes(c, module_path) else { return Ok(Vec::new()); };
    let sources = module_java_sources(p, root, &m.path)?;
    if sources.is_empty() { return Ok(Vec::new()); }
    if !p.exists(&classes_rel)? {
        return Ok(vec![CompileIssue {
            module: m.path.clone(),
            classes: classes_rel,
            reason: "classes 目录不存在".into(),
            stale_old: None,
            stale_new: None,
        }]);
    }
    let infos: Vec<SourceClassInfo> = sources
        .iter()
        .filter_map(|source| module_source_info(p, &m.path, &classes_rel, source))
        .collect();
    evaluate_source_infos(p, root, &m.path, &classes_rel, &infos, false)
}

#[derive(Debug)]
struct CheckedJavaFile {
    module: String,
    old_class: String,
    new_class: Option<String>,
}

#[derive(Debug)]
struct TargetedDiagnosis {
    issues: Vec<CompileIssue>,
    checked: Vec<CheckedJavaFile>,
    unverified_files: Option<usize>,
}

/// 只校验本次在途/快速编译的 Java 变更文件：直接核对其对应 class 与同名迁包残留，
/// 绝不 find_files/读取同模块其他源码；没有可校验文件时也不回退全量 diagnose。
fn diagnose_java_files(
    p: &Project,
    root: &str,
    c: &Config,
    files: &[String],
) -> Result<TargetedDiagnosis, Error> {
    diagnose_java_files_with_baseline(p, root, c, files, &[])
}

fn diagnose_java_files_with_baseline(
    p: &Project,
    root: &str,
    c: &Config,
    files: &[String],
    baseline: &[fast::TargetBaseline],
) -> Result<TargetedDiagnosis, Error> {
    let mut diagnosis = TargetedDiagnosis { issues: Vec::new(), checked: Vec::new(), unverified_files: None };
    if c.build_tool != "mvn" || files.is_empty() {
        return Ok(diagnosis);
    }
    let reactor = reactor_modules_cached(p, root, c);
    let fold = windows_fs(root);
    let mut by_module: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for file in files {
        if !file.replace('\\', "/").ends_with(".java") { continue; }
        let Some(rel) = rel_from_abs(root, file) else { continue; };
        let Some(module) = module_for_path(root, file, c) else { continue; };
        if !in_reactor(reactor.as_ref(), &module, fold) { continue; }
        let module_norm = norm_rel(&module);
        let prefix = if module_norm.is_empty() { String::new() } else { format!("{module_norm}/") };
        let Some(rest) = strip_rel_prefix(&rel, &prefix, fold) else { continue; };
        let rest_cmp = if fold { rest.to_ascii_lowercase() } else { rest.to_owned() };
        if !rest_cmp.starts_with("src/main/java/") { continue; }
        let rel_key = if fold { rel.to_ascii_lowercase() } else { rel.clone() };
        if seen.insert((module.clone(), rel_key)) {
            by_module.entry(module).or_default().push(rel);
        }
    }
    let total_files: usize = by_module.values().map(Vec::len).sum();
    if total_files > MAX_SYNC_FINGERPRINT_READS {
        diagnosis.unverified_files = Some(total_files);
        return Ok(diagnosis);
    }
    for (module, mut sources) in by_module {
        sources.sort();
        let Some(classes_rel) = module_classes(c, &module) else { continue; };
        let mut infos: Vec<SourceClassInfo> = Vec::new();
        for source in &sources {
            #[cfg(test)]
            note_sync_java_read();
            if let Some(info) = module_source_info(p, &module, &classes_rel, source) {
                infos.push(info);
            }
        }
        if infos.is_empty() { continue; }
        for info in &infos {
            diagnosis.checked.push(CheckedJavaFile {
                module: module.clone(),
                old_class: info.old_class.clone(),
                new_class: info.new_class.clone(),
            });
        }
        if !p.exists(&classes_rel)? {
            diagnosis.issues.push(CompileIssue {
                module,
                classes: classes_rel,
                reason: "classes 目录不存在".into(),
                stale_old: None,
                stale_new: None,
            });
            continue;
        }
        diagnosis.issues.extend(evaluate_source_infos(p, root, &module, &classes_rel, &infos, true)?);
        if !baseline.is_empty() {
            for info in &infos {
                let Some(new_class) = info.new_class.as_deref() else { continue; };
                if !matches!(p.exists(new_class), Ok(true)) { continue; }
                if fast::target_updated_since(p, new_class, baseline) { continue; }
                let issue = CompileIssue {
                    module: module.clone(),
                    classes: classes_rel.clone(),
                    reason: format!("本轮编译未更新目标 class：{new_class}"),
                    stale_old: None,
                    stale_new: Some(new_class.to_owned()),
                };
                if !diagnosis.issues.contains(&issue) {
                    diagnosis.issues.push(issue);
                }
            }
        }
    }
    diagnosis.issues.sort_by(|a, b| a.module.cmp(&b.module));
    Ok(diagnosis)
}

fn issue_matches_checked_file_with(issue: &CompileIssue, checked: &CheckedJavaFile, fold: bool) -> bool {
    let same = |a: &str, b: &str| if fold { a.eq_ignore_ascii_case(b) } else { a == b };
    if !same(&issue.module, &checked.module) { return false; }
    if issue.stale_old.is_some() || issue.stale_new.is_some() {
        if let Some(old) = issue.stale_old.as_deref() {
            return same(old, &checked.old_class);
        }
        return checked.new_class.as_deref().is_some_and(|new_class| {
            issue.stale_new.as_deref().is_some_and(|stale_new| same(stale_new, new_class))
        });
    }
    // 模块级异常（classes 目录不存在 / 无 class）只能由完整检查或修复复检清除，
    // 单个文件局部成功不能把模块异常误清为正常。
    checked.new_class.as_deref().is_some_and(|new_class| {
        let expected = missing_class_reason(new_class);
        if fold { issue.reason.eq_ignore_ascii_case(&expected) } else { issue.reason == expected }
    })
}

fn issue_matches_checked_file(issue: &CompileIssue, checked: &CheckedJavaFile) -> bool {
    issue_matches_checked_file_with(issue, checked, false)
}

/// 只替换被本次文件级复检命中的旧异常，保留同模块/其他模块未复检的既有异常。
fn merge_targeted_issues_with(s: &mut State, diagnosis: TargetedDiagnosis, fold: bool) {
    let checked = diagnosis.checked;
    s.compile_issues.retain(|issue| !checked.iter().any(|item| issue_matches_checked_file_with(issue, item, fold)));
    for issue in diagnosis.issues {
        if !s.compile_issues.contains(&issue) {
            s.compile_issues.push(issue);
        }
    }
    s.compile_issues.sort_by(|a, b| a.module.cmp(&b.module));
}

fn merge_targeted_issues(s: &mut State, diagnosis: TargetedDiagnosis, fold: bool) {
    merge_targeted_issues_with(s, diagnosis, fold);
}

pub(super) fn diagnose(
    p: &Project,
    root: &str,
    c: &Config,
    only: Option<&[String]>,
) -> Result<Vec<CompileIssue>, Error> {
    let mut issues = Vec::new();
    let reactor = reactor_modules_fresh(p, root, c);
    for m in maven_modules(c) {
        if let Some(only) = only {
            if !only.iter().any(|path| path == &m.path) { continue; }
        }
        issues.extend(diagnose_module_in(p, root, c, &m.path, reactor.as_ref())?);
    }
    issues.sort_by(|a, b| a.module.cmp(&b.module));
    Ok(issues)
}

pub(super) fn issues(root: &str) -> Result<Vec<CompileIssue>, Error> {
    Ok(read(root)?.compile_issues)
}

pub(super) fn issue_summary(issues: &[CompileIssue]) -> String {
    issues.iter()
        .map(|i| format!("{}（{}）", if i.module.is_empty() { "根模块" } else { &i.module }, i.reason))
        .collect::<Vec<_>>()
        .join("；")
}

fn merge_module_issues(s: &mut State, modules: &[String], found: Vec<CompileIssue>) {
    s.compile_issues.retain(|i| !modules.iter().any(|m| m == &i.module));
    s.compile_issues.extend(found);
    s.compile_issues.sort_by(|a, b| a.module.cmp(&b.module));
}

/// 初始化/配置保存后记录一次全量检查结果；不额外弹成功通知。
pub(super) fn record_issues(p: &Project, root: &str, c: &Config) -> Result<Vec<CompileIssue>, Error> {
    let found = diagnose(p, root, c, None)?;
    let mut s = read(root)?;
    s.compile_issues = found.clone();
    s.unverified_java = None;
    if !found.is_empty() {
        s.last_compile_ok = Some(false);
        s.last_compile_ms = None;
    }
    persist(root, &s)?;
    Ok(found)
}

/// 保存事件只检查路径归属的单个模块，避免每次保存扫描整个多模块工程。
fn module_for_path(root: &str, path: &str, c: &Config) -> Option<String> {
    let rel = rel_from_abs(root, path)?;
    let fold = windows_fs(root);
    let mut best: Option<&Module> = None;
    let mut best_len = 0usize;
    for m in c.modules.iter().filter(|m| m.enabled) {
        let module = norm_rel(&m.path);
        let prefix = if module.is_empty() { String::new() } else { format!("{module}/") };
        if strip_rel_prefix(&rel, &prefix, fold).is_some() && module.len() > best_len {
            best = Some(m);
            best_len = module.len();
        }
    }
    best.map(|m| m.path.clone())
}

pub(super) fn check(p: &Project, root: &str, c: &Config) -> Result<String, Error> {
    let found = diagnose(p, root, c, None)?;
    let mut s = read(root)?;
    s.compile_issues = found.clone();
    s.unverified_java = None;
    if !found.is_empty() {
        s.last_compile_ok = Some(false);
        s.last_compile_ms = None;
    }
    persist(root, &s)?;
    let message = if found.is_empty() {
        "编译产物检查通过：已配置的 Maven 模块均有 class 文件。".to_owned()
    } else {
        format!("编译产物异常：{}；请点击「一键修复」。", issue_summary(&found))
    };
    set_ui_message(root, if found.is_empty() { "info" } else { "error" }, &message);
    status_window(root, &s, &message);
    host::refresh_view("modules");
    Ok(message)
}

/// Echo 面板运行服务前的全量产物闸门：发现缺失或同名迁包残留时阻止启动/打包。
pub(super) fn preflight_run(p: &Project, root: &str, c: &Config) -> Result<Option<String>, Error> {
    let mut s = read(root)?;
    // 不在点击回调里全仓重扫描：已有缓存的产物问题直接拦截；否则仅检查启动模块。
    let mut found = s.compile_issues.clone();
    if found.is_empty() {
        if let Some(module) = exploded::startup_module(c) {
            found = diagnose(p, root, c, Some(&[module]))?;
        }
    }
    let changed = s.compile_issues != found;
    s.compile_issues = found.clone();
    if !found.is_empty() {
        s.last_compile_ok = Some(false);
        s.last_compile_ms = None;
    }
    if changed { persist(root, &s)?; }
    if found.is_empty() { return Ok(None); }
    let msg = format!("运行前检查发现编译产物异常：{}；已拦截启动，请点击「一键修复」。", issue_summary(&found));
    set_ui_message(root, "error", &msg);
    status_window(root, &s, &msg);
    host::refresh_view("modules");
    Ok(Some(msg))
}

fn maven_status_files(module_path: &str) -> Vec<String> {
    let base = join_rel(module_path, "target/maven-status/maven-compiler-plugin/compile/default-compile");
    vec![format!("{base}/inputFiles.lst"), format!("{base}/createdFiles.lst")]
}

/// 只对异常模块的可恢复增量状态做备份并清空；不改其他模块 target，也不删除文件。
fn invalidate_maven_status(p: &Project, modules: &[String]) {
    for module in modules {
        for file in maven_status_files(module) {
            match p.exists(&file) {
                Ok(true) => {
                    let backup = format!("{file}.echo-repair-backup");
                    let result = p.read_file(&file).and_then(|text| {
                        p.write_file(&backup, &text)?;
                        p.write_file(&file, "")
                    });
                    if let Err(e) = result {
                        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 备份/失效增量状态失败 {file}：{e}"));
                    }
                }
                Ok(false) => {}
                Err(e) => host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 读取增量状态失败 {file}：{e}")),
            }
        }
    }
}

fn restore_maven_status(p: &Project, modules: &[String]) {
    for module in modules {
        for file in maven_status_files(module) {
            let backup = format!("{file}.echo-repair-backup");
            if matches!(p.exists(&backup), Ok(true)) {
                if let Ok(text) = p.read_file(&backup) {
                    if let Err(e) = p.write_file(&file, &text) {
                        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 恢复增量状态失败 {file}：{e}"));
                    }
                }
            }
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 旧产物以十六进制文本备份到项目 `.echo-agent/repair-backup/`，避免 SDK 不支持移动/删除时丢失原文件。
fn backup_stale_artifacts(p: &Project, issues: &[CompileIssue]) -> Result<Vec<String>, Error> {
    let mut backups = Vec::new();
    for issue in issues {
        let Some(old) = issue.stale_old.as_deref() else { continue; };
        let old_clean = old.replace('\\', "/");
        let old_clean = old_clean.trim_start_matches('/');
        if old_clean.split('/').any(|part| part == "..") {
            return Err(format!("拒绝备份越界旧产物路径：{old}").into());
        }
        let bytes = p.read_bytes(old_clean).map_err(|e| Error::Failed(format!("备份旧产物失败：无法读取 {old_clean}（{e}）；未修改任何产物")))?;
        let backup = format!(".echo-agent/repair-backup/{old_clean}.hex");
        p.write_file(&backup, &hex_encode(&bytes))
            .map_err(|e| Error::Failed(format!("备份旧产物失败：无法写入 {backup}（{e}）；未修改任何产物")))?;
        backups.push(backup);
    }
    Ok(backups)
}

pub(super) fn repair_extra_args(modules: &[String]) -> Vec<String> {
    if modules.is_empty() || modules.iter().any(|m| m.trim().is_empty()) {
        return Vec::new();
    }
    vec!["-pl".into(), modules.join(","), "-am".into()]
}

/// 受限模块级重建只允许 `-pl <异常模块>`，绝不追加 `-am` 或执行全局 clean。
pub(super) fn repair_clean_extra_args(modules: &[String]) -> Result<Vec<String>, String> {
    let clean = validate_clean_module_paths(modules)?;
    Ok(vec!["-pl".into(), clean.join(","), "clean".into()])
}

fn clean_module_path_ok(module: &str) -> bool {
    if module.is_empty() || module.trim() != module {
        return false;
    }
    if module.starts_with('/') || module.starts_with('-') || module.starts_with('!') {
        return false;
    }
    if module.contains('\\') || module.contains(':') {
        return false;
    }
    if module.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, ',' | '*' | '?' | '!' | '[' | ']' | ';' | '=' | '@')
    }) {
        return false;
    }
    let parts: Vec<&str> = module.split('/').collect();
    if parts.iter().any(|part| part.is_empty() || *part == "." || *part == "..") {
        return false;
    }
    true
}

fn validate_clean_module_paths(modules: &[String]) -> Result<Vec<String>, String> {
    if modules.is_empty() {
        return Err("没有可确认的迁包模块，已拒绝清理".into());
    }
    let mut clean = BTreeSet::new();
    for module in modules {
        if !clean_module_path_ok(module) {
            return Err(format!("拒绝清理不可靠的模块路径：{module:?}（禁止空路径、根模块、越界、排除/通配或选项注入）"));
        }
        clean.insert(module.clone());
    }
    Ok(clean.into_iter().collect())
}

fn module_is_aggregator(p: &Project, module: &str) -> Result<bool, String> {
    let pom = format!("{module}/pom.xml");
    let text = p.read_file(&pom)
        .map_err(|e| format!("无法读取模块 {module} 的 pom.xml，无法确认非聚合模块，已拒绝清理：{e}"))?;
    let stripped = without_xml_comments(&text);
    if stripped.contains("<modules>") {
        return Ok(true);
    }
    let mut rest = stripped.as_str();
    while let Some(start) = rest.find("<packaging>") {
        let after = &rest[start + "<packaging>".len()..];
        let Some(end) = after.find("</packaging>") else { break; };
        if after[..end].trim().eq_ignore_ascii_case("pom") {
            return Ok(true);
        }
        rest = &after[end + "</packaging>".len()..];
    }
    Ok(false)
}

/// 严格校验本次清理范围：只允许本项目启用、当前诊断确认的同名迁包模块，
/// 且必须是非聚合、在 reactor 内、路径非空/非根/不越界/无排除或通配符。
pub(super) fn validate_repair_clean_modules(
    p: &Project,
    c: &Config,
    issues: &[CompileIssue],
    modules: &[String],
) -> Result<Vec<String>, String> {
    let paths = validate_clean_module_paths(modules)?;
    let mut clean = Vec::new();
    for module in paths {
        if !c.modules.iter().any(|m| m.enabled && m.path == module) {
            return Err(format!("拒绝清理未启用的非本次项目模块：{module}"));
        }
        if !issues.iter().any(|i| i.module == module && i.stale_old.is_some() && i.stale_new.is_some()) {
            return Err(format!("拒绝清理非本次确认的同名迁包模块：{module}"));
        }
        let root = p.root().unwrap_or_default();
        if let Some(reactor) = reactor_modules_fresh(p, &root, c) {
            if !in_reactor(Some(&reactor), &module, windows_fs(&root)) {
                return Err(format!("拒绝清理不在当前 Maven reactor 的模块：{module}"));
            }
        }
        if module_is_aggregator(p, &module)? {
            return Err(format!("拒绝清理聚合模块：{module}"));
        }
        clean.push(module);
    }
    Ok(clean)
}

pub(super) fn repair(p: &Project, root: &str, c: &Config) -> Result<String, Error> {
    let mut s = read(root)?;
    if s.running.is_some() || s.compile_requested {
        let message = "编译或修复正在进行中，已忽略重复点击；完成或失败后可重试。";
        set_ui_message(root, "info", message);
        host::refresh_view("modules");
        return Ok(message.into());
    }
    if c.build_tool != "mvn" {
        return Err("一键修复仅支持 Maven 项目，请沿用项目 Maven 构建".into());
    }
    let found = diagnose(p, root, c, None)?;
    s.compile_issues = found.clone();
    s.unverified_java = None;
    s.abi_before.clear();
    s.abi_candidates.clear();
    s.pending_resources.clear();
    s.inflight_pending.clear();
    s.inflight_resources.clear();
    s.inflight_active = false;
    if found.is_empty() {
        persist(root, &s)?;
        status_window(root, &s, "未发现编译产物异常");
        set_ui_message(root, "info", "未发现编译产物异常，无需修复。");
        host::refresh_view("modules");
        return Ok("未发现编译产物异常，无需修复。".into());
    }
    let mut modules: Vec<String> = found.iter().map(|i| i.module.clone()).collect();
    modules.sort();
    modules.dedup();
    let stale: Vec<CompileIssue> = found.iter().filter(|i| i.stale_old.is_some()).cloned().collect();
    let clean = !stale.is_empty();
    let clean_modules = if clean {
        let mut stale_modules: Vec<String> = stale.iter().map(|i| i.module.clone()).collect();
        stale_modules.sort();
        stale_modules.dedup();
        let clean_modules = match validate_repair_clean_modules(p, c, &found, &stale_modules) {
            Ok(modules) => modules,
            Err(reason) => {
                let text = format!("未执行清理：{reason}；请先修正模块配置或重新检查。");
                set_ui_message(root, "error", &text);
                status_window(root, &s, &text);
                host::refresh_view("modules");
                return Err(text.into());
            }
        };
        let details = stale.iter().map(|i| format!(
            "模块 {}：旧产物 {} → 声明路径 {}",
            if i.module.is_empty() { "根模块" } else { &i.module },
            i.stale_old.as_deref().unwrap_or(""),
            i.stale_new.as_deref().unwrap_or(""),
        )).collect::<Vec<_>>().join("\n");
        let body = format!(
            "{details}\n\n将先仅备份旧 class 到项目 .echo-agent/repair-backup/（不备份完整 target），再只对确认的迁包模块 {} 执行受限 Maven clean（仅 -pl 这些模块，不使用 -am、不做全局 clean、不删除源码）；选中模块的 target 目录会被清空。清理成功后自动用普通 -pl 异常模块 -am 重新编译并重打启动 JAR。确定继续吗？",
            clean_modules.join("、")
        );
        if !host::confirm("修复同名迁包残留", &body)? {
            return Err(Error::Cancelled);
        }
        let _backups = backup_stale_artifacts(p, &stale)?;
        clean_modules
    } else {
        Vec::new()
    };
    invalidate_maven_status(p, &modules);
    s.repair_modules = modules.clone();
    s.repair_clean = clean;
    s.compile_requested = true;
    s.compile_started_at.get_or_insert_with(now);
    s.last_compile_ms = None;
    s.clear_dirty();
    s.mark_tracked();
    persist(root, &s)?;
    status_window(root, &s, "正在修复异常模块的编译产物（Maven 串行）");
    set_ui_message(root, "info", if clean { "正在清理确认的迁包模块（Maven clean，仅模块级）…" } else { "正在修复编译产物，完成后自动复检…" });
    host::refresh_view("modules");
    let args = if clean {
        repair_clean_extra_args(&clean_modules).map_err(Error::from)?
    } else {
        repair_extra_args(&modules)
    };
    let config_id = if clean { "repair-clean" } else { "repair" };
    match host::start_run(config_id, &args, false) {
        Ok(id) => {
            s.started(id);
            s.compile_requested = false;
            s.mark_tracked();
            persist(root, &s)?;
            status_window(root, &s, "正在修复编译产物（Maven 串行）");
            Ok("修复编译已请求，正在串行编译，完成后自动复检。".into())
        }
        Err(e) => {
            s.compile_requested = false;
            s.repair_modules.clear();
            s.repair_clean = false;
            s.last_compile_ok = Some(false);
            s.last_compile_ms = None;
            s.compile_started_at = None;
            restore_maven_status(p, &modules);
            let _ = persist(root, &s);
            let message = format!("修复编译请求失败：{e}；原增量状态已恢复，可重试。");
            set_ui_message(root, "error", &message);
            status_window(root, &s, &message);
            host::refresh_view("modules");
            Err(message.into())
        }
    }
}

fn path_key(path: &str) -> String {
    canonical_root(path)
}

/// 统计一批路径中不同 `.java` 文件数量；Windows 下按路径键忽略大小写去重。
fn distinct_java_files<'a>(paths: impl IntoIterator<Item = &'a String>) -> usize {
    let mut seen = BTreeSet::new();
    for path in paths {
        if path.replace('\\', "/").ends_with(".java") {
            seen.insert(path_key(path));
        }
    }
    seen.len()
}

fn relevant(root: &str, path: &str, c: &Config) -> bool {
    let Some(rel) = rel_from_abs(root, path) else { return false; };
    let fold = windows_fs(root);
    c.modules.iter().filter(|m| m.enabled).any(|m| {
        let module = relative(&m.path).unwrap_or_default();
        let prefix = if module.is_empty() { String::new() } else { format!("{module}/") };
        let Some(rest) = strip_rel_prefix(&rel, &prefix, fold) else { return false; };
        let rest_file = if fold { rest.to_ascii_lowercase() } else { rest.to_owned() };
        if rest_file.contains("/target/") || rest_file.starts_with("target/") || rest_file.starts_with("build/")
            || rest_file.ends_with("rebel.xml") || rest_file.contains(".jrebel-backup") { return false; }
        (rest_file.starts_with("src/main/java/") && rest_file.ends_with(".java"))
            || (rest_file.starts_with("src/main/kotlin/") && rest_file.ends_with(".kt"))
            || m.resources.iter().any(|r| {
                let r = norm_rel(r);
                let r = if fold { r.to_ascii_lowercase() } else { r };
                rest_file.starts_with(&format!("{}/", r.trim_end_matches('/')))
            })
    })
}

/// 仅识别本项目已启用模块 `target/classes` 下 `.class` 落盘；用于在途编译结果提前读取触发。
fn is_project_class_output(root: &str, path: &str, c: &Config) -> bool {
    let Some(rel) = rel_from_abs(root, path) else { return false; };
    let fold = windows_fs(root);
    let rel_norm = rel.replace('\\', "/");
    let rel_check = if fold { rel_norm.to_ascii_lowercase() } else { rel_norm };
    if !rel_check.ends_with(".class") { return false; }
    c.modules.iter().filter(|m| m.enabled).any(|m| {
        let module = relative(&m.path).unwrap_or_default();
        let prefix = if module.is_empty() { String::new() } else { format!("{module}/") };
        let Some(rest) = strip_rel_prefix(&rel_check, &prefix, fold) else { return false; };
        let rest = if fold { rest.to_ascii_lowercase() } else { rest.to_owned() };
        rest.starts_with("target/classes/")
    })
}

fn fingerprint(p: &Project, path: &str) -> Result<Option<u64>, Error> {
    match p.read_file(path) {
        Ok(text) => {
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            text.hash(&mut hash);
            Ok(Some(hash.finish()))
        }
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

fn snapshot(p: &Project, root: &str, c: &Config, s: &mut State, seed: bool) -> Result<(), Error> {
    for editor in host::open_editors()? {
        if relevant(root, &editor.path, c) {
            let key = path_key(&editor.path);
            let hash = fingerprint(p, &editor.path)?;
            if seed { s.fingerprints.insert(key, hash); }
            else { s.record_change(key, editor.path.clone(), hash, now(), IDLE_MS, false); }
        }
    }
    Ok(())
}

pub(super) fn compile_time_text(timestamp: Option<u64>) -> String {
    let Some(timestamp) = timestamp else { return "暂无".into(); };
    let seconds = timestamp / 1000 + 8 * 3600;
    let days = seconds / 86400;
    let (year, month, day) = civil_date(days as i64);
    format!("{year}年{month}月{day}日 {:02}:{:02}:{:02}（北京时间）", seconds / 3600 % 24, seconds / 60 % 60, seconds % 60)
}

/// 供自动 Mapper 刷新回执计算总耗时：最近一次触发编译/同步的变更起始时间。
pub(super) fn last_change_timestamp(root: &str) -> Option<u64> {
    read(root).ok().and_then(|s| s.last_change_at)
}

fn compile_duration_text(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1_000.0)
    }
}

/// 轻量分段时间文本：只输出毫秒数，不包含源码/XML 内容。
pub(super) fn timing_text(root: &str) -> String {
    let Ok(s) = read(root) else { return String::new(); };
    let mut parts: Vec<String> = Vec::new();
    if let Some(ms) = s.last_change_to_compile_ms {
        parts.push(format!("变更到编译 {ms}ms"));
    }
    if let Some(ms) = s.last_compile_ms {
        parts.push(format!("编译 {ms}ms"));
    }
    if let Some(ms) = s.last_handoff_to_redefined_ms {
        parts.push(format!("交接到重定义事件 {ms}ms"));
    }
    if let Some((_, Some(ms))) = matched_effect(root, &s) {
        parts.push(format!("变更到匹配回执 {ms}ms"));
    }
    parts.join("，")
}

/// 记录宿主类重定义事件到达时间，计算与最近一次交接的间隔；不可靠关联时保持为空。
pub(super) fn record_redefined_event(root: &str) {
    if let Ok(mut s) = read(root) {
        if let Some(handoff) = s.last_handoff_at {
            s.last_handoff_to_redefined_ms = Some(now().saturating_sub(handoff));
            let _ = persist(root, &s);
        }
    }
}

fn last_result_summary(s: &State) -> Option<String> {
    match s.last_compile_ok {
        Some(false) => Some("编译失败".into()),
        Some(true) => Some(match (s.last_compile_ms, s.last_sync_only) {
            (Some(ms), true) => format!("同步完成 {}", compile_duration_text(ms)),
            (None, true) => "同步完成".into(),
            (Some(ms), false) => format!("编译完成 {}", compile_duration_text(ms)),
            (None, false) => "编译完成".into(),
        }),
        None => None,
    }
}

fn matched_effect(root: &str, s: &State) -> Option<(String, Option<u64>)> {
    if s.last_compile_ok != Some(true) { return None; }
    if let Some(effect) = redefined::auto_effect_for_change(root, s.change_seq) {
        return Some(effect);
    }
    if !s.last_sync_only {
        if let Some(effect) = redefined::echo_java_effect_for_change(root, s.change_seq, s.last_change_at, s.last_compile_at) {
            return Some(effect);
        }
    }
    None
}

fn compact_effect_label(label: &str) -> &str {
    if label.starts_with("已生效") {
        "已生效"
    } else if label.starts_with("待生效") {
        "待生效"
    } else if label.starts_with("未生效") {
        "未生效"
    } else {
        label
    }
}

/// 状态栏精简结果：同步/编译耗时 + 匹配的实际生效总耗时；YAML 待重启；失败只显示失败不遮盖。
fn status_result_suffix(root: &str, s: &State) -> String {
    let Some(summary) = last_result_summary(s) else { return String::new(); };
    if s.last_compile_ok != Some(true) {
        return format!(" · {summary}");
    }
    let effect = if let Some((label, total)) = matched_effect(root, s) {
        let compact = compact_effect_label(&label);
        match (compact, total) {
            ("已生效", Some(ms)) => format!(" · 已生效（总耗时 {}）", compile_duration_text(ms)),
            _ => format!(" · {compact}"),
        }
    } else if s.last_sync_only {
        match s.last_sync_note.as_deref() {
            Some(note) if note.contains("待手动重启") => " · 待重启".to_owned(),
            Some(note) if note.contains("等待") => " · 待生效".to_owned(),
            _ => String::new(),
        }
    } else {
        String::new()
    };
    format!(" · {summary}{effect}")
}

fn civil_date(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + i64::from(m <= 2), m, d)
}

fn status_label(root: &str, s: &State) -> String {
    let switch = if s.enabled { "开" } else { "关" };
    if stale_tracking(s) {
        format!("上次状态未确认 · 自动{switch}")
    } else if s.pending_run.is_some() {
        format!("运行请求中 · 自动{switch}")
    } else if s.app_running.is_some() {
        format!("运行中 · 自动{switch}{}", status_result_suffix(root, s))
    } else if s.running.is_some() || s.compile_requested {
        format!("编译中 · 自动{switch}")
    } else if s.package_running.is_some() {
        format!("打包中 · 自动{switch}")
    } else if s.run_failure_detail().is_some() {
        format!("启动失败 · 自动{switch}")
    } else if s.enabled && s.dirty_at.is_some() {
        format!("{} · 自动开", waiting_label(s))
    } else if let Some(count) = s.unverified_java {
        format!("待手动检查（{count} 个 Java）· 自动{switch}")
    } else {
        format!("自动{switch}{}", status_result_suffix(root, s))
    }
}

const ACTIVE_ROOT_KEY: &str = "auto-active-root";

fn waiting_label(s: &State) -> &'static str {
    match s.idle_ms() {
        0..=250 => "等待0.25秒",
        0..=DOCUMENT_IDLE_MS => "等待0.8秒",
        _ => "等待1.2秒",
    }
}

fn build_status_item(root: &str, s: &State, detail: &str) -> StatusItem {
    let text = format!("Echo Hot Reload: {}", status_label(root, s));
    let unverified = stale_tracking(s);
    let run = if unverified { "上次运行未确认，请点「重新同步」".to_owned() }
        else if s.pending_run.is_some() { "运行请求中".to_owned() }
        else if s.app_running.is_some() { "运行中".to_owned() }
        else if s.package_running.is_some() { "打包中".to_owned() }
        else { match (s.last_run_ok, s.last_run_exit) {
            (Some(true), _) => "上次运行已结束".to_owned(),
            (Some(false), Some(RunExit::Code(code))) => format!("启动失败（退出码 {code}），可重试"),
            (Some(false), Some(RunExit::Unknown)) => "启动失败（退出码未知），可重试；请到 Debug 控制台查看输出".into(),
            (Some(false), Some(RunExit::NotStarted)) | (Some(false), None) => "上次运行失败，可重试".into(),
            (Some(false), Some(RunExit::Killed)) => "上次服务已停止".into(),
            (None, _) => "未运行".into(),
        } };
    let compile = if unverified { "上次编译未确认，请点「重新同步」".to_owned() }
        else if s.running.is_some() || s.compile_requested { "编译中".to_owned() }
        else if let Some(count) = s.unverified_java { format!("批量改动（{count} 个 Java）未逐项核验，请手动检查编译产物") }
        else { match (s.last_compile_ok, s.last_compile_ms) {
            (Some(true), Some(ms)) if s.last_sync_only => format!("上次同步成功，耗时 {}（未启动 Maven）", compile_duration_text(ms)),
            (Some(true), None) if s.last_sync_only => "上次同步成功（未启动 Maven）".to_owned(),
            (Some(true), Some(ms)) => format!("上次编译成功，耗时 {}", compile_duration_text(ms)),
            (Some(true), None) => "上次编译成功".to_owned(),
            (Some(false), _) => "上次编译失败，可重试".to_owned(),
            (None, _) => "尚未编译".to_owned(),
        } };
    let switch = if s.enabled { "开" } else { "关" };
    let action = if unverified { "上次状态未确认" }
        else if s.pending_run.is_some() { "运行请求中" }
        else if s.app_running.is_some() { "运行中" }
        else if s.package_running.is_some() { "打包中" }
        else if s.running.is_some() || s.compile_requested { "编译中" }
        else if s.enabled && s.dirty_at.is_some() { waiting_label(s) }
        else if s.unverified_java.is_some() { "待手动检查" }
        else { "空闲" };
    let change_line = match s.last_change.as_deref() {
        Some(change) => format!("\n最近变更：{change}"),
        None => String::new(),
    };
    let mut timing_parts: Vec<String> = Vec::new();
    if let Some(ms) = s.last_change_to_compile_ms {
        timing_parts.push(format!("变更到编译 {ms}ms"));
    }
    if let Some(ms) = s.last_compile_ms {
        timing_parts.push(format!("编译 {ms}ms"));
    }
    if let Some(ms) = s.last_handoff_to_redefined_ms {
        timing_parts.push(format!("交接到重定义事件 {ms}ms"));
    }
    if let Some((_, Some(ms))) = matched_effect(root, s) {
        timing_parts.push(format!("变更到匹配回执 {ms}ms"));
    }
    let effect_line = if s.last_compile_ok == Some(true) {
        if let Some((label, total)) = matched_effect(root, s) {
            let timing = total.map(|ms| format!("（总耗时 {ms}ms）")).unwrap_or_default();
            format!("\n实际生效：{label}{timing}")
        } else if let Some(note) = s.last_sync_only.then(|| s.last_sync_note.as_deref()).flatten() {
            format!("\n实际生效：{note}")
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let timing_line = if timing_parts.is_empty() { String::new() } else { format!("\n分段时间：{}", timing_parts.join("，")) };
    StatusItem {
        text,
        tooltip: Some(format!(
            "{detail}\n自动编译：{switch}（{compile}；上次成功：{}）\n当前动作：{action}\n运行：{run}{change_line}{effect_line}{timing_line}\n点击切换自动编译。开启后按末次防抖执行 Save All（文档约0.8秒、保存/单文件约0.25秒、多文件批量约1.2秒），仅编译所选模块；手动「编译更新」立即执行。卡住时可在面板点「重新同步」清除本地请求占位（不会停止进程）。",
            compile_time_text(s.last_compile_at)
        )),
        command: Some("auto-toggle".into()),
    }
}

fn neutral_status_item() -> StatusItem {
    StatusItem {
        text: "Echo Hot Reload".into(),
        tooltip: Some("打开 Echo Hot Reload 面板查看当前项目的运行、编译与自动编译状态。".into()),
        command: Some("auto-toggle".into()),
    }
}

fn status_window(root: &str, s: &State, detail: &str) {
    status_window_with(root, s, detail, |item| host::set_window_status_item("auto", item));
}

fn status_window_with<F>(root: &str, s: &State, detail: &str, set_window: F)
where
    F: FnOnce(&StatusItem) -> Result<(), Error>,
{
    // 窗口状态项和上下文必须发布到同一归属窗口：无窗口、或当前窗口不是该项目时直接放弃，
    // 避免 set_window_status_item 失败后继续调用 set_context 落到全局。
    if !current_window_matches(root) { return; }
    let item = build_status_item(root, s, detail);
    if let Err(e) = set_window(&item) {
        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 状态项更新失败: {e}"));
        return;
    }
    publish_context_window(root, s);
}

fn current_window_matches(root: &str) -> bool {
    host::invoking_project()
        .and_then(|p| p.root().ok())
        .is_some_and(|current| same_root(&current, root))
}

const CONTEXT_RUN: &str = "run-state";
const CONTEXT_COMPILE: &str = "compile-state";
const CONTEXT_AUTO: &str = "auto-enabled";

fn run_state(s: &State) -> &'static str {
    if s.pending_run.is_some() || s.package_running.is_some() {
        "preparing"
    } else if s.app_running.is_some() {
        "running"
    } else {
        "idle"
    }
}

fn compile_state(s: &State) -> &'static str {
    if s.running.is_some() || s.compile_requested {
        "compiling"
    } else {
        match s.last_compile_ok {
            Some(true) => "ok",
            Some(false) => "failed",
            None => "idle",
        }
    }
}

/// 顶部三按钮的 `when` 上下文；键名与值类型与宿主 `context.ts` 求值器一致。
fn publish_context_window(root: &str, s: &State) {
    if !current_window_matches(root) { return; }
    for (key, value) in [(CONTEXT_RUN, run_state(s)), (CONTEXT_COMPILE, compile_state(s))] {
        if let Err(e) = host::set_context(key, value) {
            host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 上下文 {key} 更新失败: {e}"));
        }
    }
    if let Err(e) = host::set_context(CONTEXT_AUTO, s.enabled) {
        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 上下文 {CONTEXT_AUTO} 更新失败: {e}"));
    }
}

/// 无归属（激活、全局定时器、项目关闭）时全局保持中性，不广播任何项目状态。
pub(super) fn reset_global_neutral() {
    let _ = host::storage::delete(ACTIVE_ROOT_KEY);
    let _ = host::remove_window_status_item("auto");
    host::set_status_item("auto", &neutral_status_item());
    host::remove_context(CONTEXT_RUN);
    host::remove_context(CONTEXT_COMPILE);
    host::remove_context(CONTEXT_AUTO);
}

pub(super) fn clear_window_status() {
    let _ = host::remove_window_status_item("auto");
    host::remove_context(CONTEXT_RUN);
    host::remove_context(CONTEXT_COMPILE);
    host::remove_context(CONTEXT_AUTO);
}

/// 插件实例重载后、尚未取得具体窗口：只恢复中性全局状态，不猜测哪个项目/窗口。
pub(super) fn restore_global_status() {
    reset_global_neutral();
}

pub(super) fn refresh_status(root: &str) -> Result<(), Error> {
    let s = read(root)?;
    status_window(root, &s, "项目自动编译状态");
    Ok(())
}

/// 仅同步工具栏上下文，不写入状态栏条目；供面板渲染路径使用。
pub(super) fn refresh_context(root: &str) -> Result<(), Error> {
    let s = read(root)?;
    publish_context_window(root, &s);
    Ok(())
}

pub(super) fn subscribe() -> Result<(), Error> {
    host::subscribe_paths("document-changed", &["**/src/main/**"])?;
    host::subscribe_paths("file-saved", &["**/src/main/**", "pom.xml", "**/pom.xml"])?;
    // 状态文件也走 files-changed 过滤；redefined/面板据此自动刷新 modules 视图。
    host::subscribe_paths("files-changed", &["**/src/main/**", "pom.xml", "**/pom.xml", ".echo-agent/status.json", "**/.echo-agent/status.json"])?;
    host::subscribe(EventKind::FileOpened)?;
    host::subscribe(EventKind::RunStarted)?;
    host::subscribe(EventKind::RunExited)?;
    host::subscribe(EventKind::ProjectClosed)?;
    Ok(())
}

pub(super) fn toggle(p: &Project, c: &Config) -> Result<Option<String>, Error> {
    let root = p.root()?;
    let mut s = read(&root)?;
    if s.enabled { s.pause(); }
    else {
        if !c.enabled { return Err("先启用当前项目的热更新配置".into()); }
        s.enabled = true;
        // Seed open buffers so enabling alone does not build or save existing work.
        snapshot(p, &root, c, &mut s, true)?;
    }
    s.manual_override = Some(s.enabled);
    persist(&root, &s)?;
    status_window(&root, &s, "自动编译状态已更新");
    let message = if s.enabled {
        "自动编译已开启（状态栏：自动开）：停止修改后保存全部并编译所选模块（文档约0.8秒、保存/单文件约0.25秒、多文件批量约1.2秒；手动「编译更新」立即执行）。".to_owned()
    } else {
        "自动编译已暂停（状态栏：自动关）；已启动的编译会正常结束。".to_owned()
    };
    set_ui_message(&root, "info", &message);
    host::refresh_view("modules");
    Ok(Some(message))
}

pub(super) fn pause(root: &str) -> Result<(), Error> {
    let mut s = read(root)?;
    s.pause();
    persist(root, &s)?;
    status_window(root, &s, "已暂停自动编译");
    Ok(())
}

/// 运行命令的前置闸门：已有启动请求/运行实例时直接返回可见原因，不重复调用宿主。
pub(super) fn run_blocked(root: &str, debug_jar: bool) -> Result<Option<String>, Error> {
    let s = read(root)?;
    if s.pending_run.is_some() || s.app_running.is_some() {
        if stale_tracking(&s) {
            return Ok(Some("上次运行状态未确认；请点面板「重新同步」后重试（不会停止进程）。".into()));
        }
        return Ok(Some("运行服务正在启动或运行中，已忽略重复点击；停止后可再次运行。".into()));
    }
    if s.package_running.is_some() && !debug_jar {
        return Ok(Some("Fat Jar 正在后台打包，完成后可再次运行。".into()));
    }
    Ok(None)
}

/// 在调用 host::start_run 之前先落盘请求 id 占位，防止快速双击穿透到宿主重复启动。
pub(super) fn mark_run_pending(root: &str) -> Result<Option<String>, Error> {
    let mut s = read(root)?;
    if s.pending_run.is_some() || s.app_running.is_some() {
        if stale_tracking(&s) {
            return Ok(Some("上次运行状态未确认；请点面板「重新同步」后重试（不会停止进程）。".into()));
        }
        return Ok(Some("运行服务正在启动或运行中，已忽略重复点击；停止后可再次运行。".into()));
    }
    s.pending_run = Some("pending".into());
    s.last_run_ok = None;
    s.last_run_exit = None;
    s.mark_tracked();
    persist(root, &s)?;
    status_window(root, &s, "已请求运行服务，正在等待宿主接收");
    set_ui_message(root, "info", "已请求运行服务，正在启动…");
    host::refresh_view("modules");
    Ok(None)
}

pub(super) fn confirm_run_pending(root: &str, id: &str) -> Result<(), Error> {
    let mut s = read(root)?;
    if s.pending_run.is_some() {
        s.pending_run = Some(id.to_owned());
        s.mark_tracked();
        persist(root, &s)?;
        status_window(root, &s, "宿主已接收运行请求，等待服务启动");
    }
    Ok(())
}

pub(super) fn run_request_failed(root: &str, error: &str) -> Result<(), Error> {
    let mut s = read(root)?;
    s.pending_run = None;
    s.last_run_ok = Some(false);
    s.last_run_exit = Some(RunExit::NotStarted);
    s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
    persist(root, &s)?;
    status_window(root, &s, &format!("运行服务请求失败：{error}"));
    Ok(())
}

fn deps_failure_text(status: Option<i32>, reason: &str) -> String {
    let code = status.map(|v| v.to_string()).unwrap_or_else(|| "未知".into());
    let hint = run_start_error_hint(reason, "mvn");
    let detail = if hint.is_empty() { reason.to_owned() } else { hint.to_owned() };
    format!(
        "后台生成启动模块运行时依赖失败（退出状态 {code}）：{detail}；已清除忙态，可重试「运行服务」，或改用显式 JAR（外部 JAR / 普通启动保持兼容）。"
    )
}

fn start_deps(p: &Project, root: &str, c: &Config, main_class: &str) -> Result<Option<String>, Error> {
    let mut s = read(root)?;
    if s.deps_running.is_some() {
        if stale_tracking(&s) {
            return Ok(Some("上次依赖生成状态未确认；请点面板「重新同步」后重试（不会停止进程）。".into()));
        }
        if !s.deps_start_after {
            s.deps_start_after = true;
            s.mark_tracked();
            persist(root, &s)?;
        }
        let message = "正在后台生成启动模块 Maven 运行时依赖，已合并重复点击；完成后自动继续启动一次。";
        set_ui_message(root, "info", message);
        host::refresh_view("modules");
        return Ok(Some(message.into()));
    }
    if let Some(message) = run_blocked(root, false)? {
        set_ui_message(root, "info", &message);
        host::refresh_view("modules");
        return Ok(Some(message));
    }
    let key = exploded::fingerprint(p, root, c);
    s.deps_running = Some("pending".into());
    s.deps_key = Some(key);
    s.deps_start_after = true;
    s.deps_main_class = Some(main_class.to_owned());
    s.last_run_ok = None;
    s.last_run_exit = None;
    s.mark_tracked();
    persist(root, &s)?;
    status_window(root, &s, "正在后台生成启动模块 Maven 运行时依赖");
    set_ui_message(root, "info", "已开始后台生成启动模块运行时依赖，完成后自动继续启动。");
    host::refresh_view("modules");
    let args = exploded::deps_maven_args(p, c);
    match host::start_run("deps", &args, false) {
        Ok(id) => {
            s.deps_running = Some(id);
            persist(root, &s)?;
            let message = "正在后台生成启动模块 Maven 运行时依赖，完成后自动继续启动一次（重复点击已合并）。";
            set_ui_message(root, "info", message);
            Ok(Some(message.into()))
        }
        Err(e) => {
            s.deps_running = None;
            s.deps_key = None;
            s.deps_start_after = false;
            s.deps_main_class = None;
            s.last_run_ok = Some(false);
            s.last_run_exit = Some(RunExit::NotStarted);
            s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
            persist(root, &s)?;
            status_window(root, &s, &format!("依赖生成请求失败：{e}"));
            set_ui_message(root, "error", &format!("{}（未使用过期缓存）", deps_failure_text(None, &e.to_string())));
            host::refresh_view("modules");
            Err(e)
        }
    }
}

/// 面板手动「重启服务」入口：仅在用户明确点击后停止当前受管进程并重新启动，绝不自动触发。
pub(super) fn restart_service(p: &Project, root: &str, c: &Config) -> Result<Option<String>, Error> {
    let mut s = read(root)?;
    if let Some(old_id) = s.app_running.take() {
        let _ = host::stop_run(&old_id);
        s.pending_run = None;
        s.last_run_ok = None;
        s.last_run_exit = None;
        persist(root, &s)?;
    }
    run_service(p, root, c)
}

/// 面板/工具栏「运行服务」统一入口：缺依赖缓存时先后台生成并立即返回；
/// 缓存就绪后校验/准备并仅启动一次；Exploded 有效时绝不打包。
pub(super) fn run_service(p: &Project, root: &str, c: &Config) -> Result<Option<String>, Error> {
    {
        let s = read(root)?;
        if s.deps_running.is_some() {
            if stale_tracking(&s) {
                let message = "上次依赖生成状态未确认；请点面板「重新同步」后重试（不会停止进程）。";
                set_ui_message(root, "info", message);
                host::refresh_view("modules");
                return Ok(Some(message.into()));
            }
            let mut s = s;
            if !s.deps_start_after {
                s.deps_start_after = true;
                s.mark_tracked();
                persist(root, &s)?;
            }
            let message = "正在后台生成启动模块 Maven 运行时依赖，已合并重复点击；完成后自动继续启动一次。";
            set_ui_message(root, "info", message);
            host::refresh_view("modules");
            return Ok(Some(message.into()));
        }
    }
    if let Some(message) = run_blocked(root, uses_managed_debug_jar(p, root, c))? {
        set_ui_message(root, "info", &message);
        host::refresh_view("modules");
        return Ok(Some(message));
    }
    match super::launch_mode(p, root, c)? {
        super::LaunchMode::NeedsDeps { main_class } => return start_deps(p, root, c, &main_class),
        super::LaunchMode::Exploded { main_class } => {
            let agent = global_agent(root, c)?;
            let jvm = crate::compose_jvm_args(root, c);
            let _ = crate::write_exploded_launch(p, root, c, &agent, &jvm, &main_class)?;
        }
        _ => {}
    }
    if let Some(message) = preflight_run(p, root, c)? {
        return Ok(Some(message));
    }
    if let Some(message) = prepare_debug_launch(p, root, c)? {
        set_ui_message(root, "info", &message);
        host::refresh_view("modules");
        return Ok(Some(message));
    }
    if let Some(message) = mark_run_pending(root)? {
        set_ui_message(root, "info", &message);
        host::refresh_view("modules");
        return Ok(Some(message));
    }
    let run_id = match host::start_run("app", &[], app_debug(c)) {
        Ok(id) => id,
        Err(e) => {
            let text = e.to_string();
            let _ = run_request_failed(root, &text);
            set_ui_message(root, "error", &app_start_error(root, c, "运行服务请求失败", &e));
            host::refresh_view("modules");
            return Err(e);
        }
    };
    confirm_run_pending(root, &run_id)?;
    let message = "已请求运行服务，正在启动；同一时间只会启动一次。";
    set_ui_message(root, "info", message);
    host::refresh_view("modules");
    Ok(Some(message.into()))
}

fn start(p: &Project, root: &str, c: &Config, s: &mut State) -> Result<(), Error> {
    s.unverified_java = None;
    if let Some(changed_at) = s.dirty_at {
        s.last_change_to_compile_ms = Some(now().saturating_sub(changed_at));
        s.last_change_at = Some(changed_at);
    }
    if !s.compile_requested {
        s.compile_requested = true;
        s.repair_modules.clear();
        s.repair_clean = false;
        let started_at = now();
        s.compile_started_at.get_or_insert(started_at);
        s.last_change_at.get_or_insert(s.dirty_at.unwrap_or(started_at));
        s.last_compile_ms = None;
        s.last_compiler_diag = None;
        s.last_sync_only = false;
        s.last_sync_note = None;
        s.mark_tracked();
        persist(root, s)?;
        status_window(root, s, "编译已请求，正在保存源码并生成映射");
        set_ui_message(root, "info", "已请求编译更新，正在保存并编译…");
        host::refresh_view("modules");
    }
    let result = (|| -> Result<(), Error> {
    // Failure to save must prevent Maven from compiling stale disk contents.
    host::execute_command("file.save", None)?;
    generate(p, c)?;
    // 快速编译改为后台任务：只在启动模块 runtime 依赖缓存有效且单模块命中时写稳定 argfile
    // 并启动宿主 javac 配置；准备阶段不同步执行 Maven/javac，也不在回调内全仓扫描。
    let touched: Vec<String> = s.pending.iter().cloned().collect();
    // 纯资源同步快路径：仅本地 Mapper XML 或 yaml/yml、<=64 件、安全无过滤时直接写 target/classes，
    // 不启动 Maven；任何不满足都跳过并继续原有编译流程。
    if !s.force_maven_compile && s.pending.is_empty() && !s.pending_resources.is_empty() {
        let resources: Vec<String> = s.pending_resources.iter().cloned().collect();
        if let Some(plan) = plan_resource_sync(p, root, c, &resources) {
            let started_at = s.compile_started_at.take();
            let elapsed_ms = started_at.map(|t| now().saturating_sub(t)).unwrap_or(0);
            return finish_resource_sync(p, root, c, s, plan, elapsed_ms, started_at).map(|_| ());
        }
    }
    // 编译前记录本次源码对应的 class 结构基线；资源改动需要 Maven 复制，不能只走 javac。
    capture_change_baseline(p, root, c, s);
    let bulk_java = distinct_java_files(touched.iter()) > MAX_SYNC_FINGERPRINT_READS;
    let force_maven = s.force_maven_compile || bulk_java;
    let prepared = if !force_maven && s.pending_resources.is_empty() && !touched.is_empty() {
        match exploded::cache_status(p, root, c) {
            Ok(Some(_)) => p.read_file(exploded::DEPS_FILE).ok()
                .and_then(|deps_cp| fast::prepare(p, root, c, &touched, &deps_cp)),
            _ => None,
        }
    } else {
        None
    };
    if let Some(prep) = prepared {
        s.compile_baseline = prep.baseline.clone();
        s.inflight_pending = std::mem::take(&mut s.pending);
        s.inflight_resources = std::mem::take(&mut s.pending_resources);
        s.inflight_active = true;
        s.javac_files = prep.files.clone();
        s.javac_module = Some(prep.module.clone());
        s.javac_args = prep.args.clone();
        let persistent = (|| -> Result<u64, String> {
            let java = crate::host_program(root);
            let jar = echo::agent_jar(root).map_err(|e| e.to_string())?;
            compiler::submit(p, root, &java, &jar, &prep.argfile, now())
        })();
        if let Ok(seq) = persistent {
            s.force_maven_compile = false;
            s.started(format!("javac-server:{seq}"));
            s.compile_requested = false;
            s.mark_tracked();
            persist(root, s)?;
            status_window(root, s, "正在后台常驻增量编译（javac）；期间修改会在本次完成后补编译一次");
            set_ui_message(root, "info", "已启动后台常驻增量编译（javac），不阻塞界面…");
            host::refresh_view("modules");
            return Ok(());
        }
        let reason = persistent.unwrap_err();
        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 常驻增量 javac 不可用（{reason}），回退原后台 javac"));
        let id = host::start_run("javac", &prep.args, false)?;
        s.force_maven_compile = false;
        s.started(id);
        s.compile_requested = false;
        s.mark_tracked();
        persist(root, s)?;
        status_window(root, s, "常驻 javac 不可用，已回退原后台 javac 编译；期间修改会在本次完成后补编译一次");
        set_ui_message(root, "info", "常驻 javac 不可用，已回退原后台 javac 编译…");
        host::refresh_view("modules");
        return Ok(());
    }    // 记录本次 Maven 编译实际提交的改动快照；编译期间新到达的改动继续留在 pending/pending_resources，
    // 不会被编译成功后的清理误删；编译失败时把快照并回 pending 以便手动重试。
    s.compile_baseline = if !bulk_java {
        fast::capture_project_baselines(p, root, c, &touched)
    } else {
        Vec::new()
    };
    s.inflight_pending = std::mem::take(&mut s.pending);
    s.inflight_resources = std::mem::take(&mut s.pending_resources);
    s.inflight_active = true;
    let id = host::start_run("compile", &[], false)?;
    s.force_maven_compile = false;
    s.started(id);
    s.compile_requested = false;
    s.mark_tracked();
    persist(root, s)?;
    status_window(root, s, "正在编译；期间修改会在本次完成后补编译一次");
    Ok(())
    })();
    if let Err(e) = &result {
        if s.inflight_active {
            s.pending.extend(std::mem::take(&mut s.inflight_pending));
            s.pending_resources.extend(std::mem::take(&mut s.inflight_resources));
            s.inflight_active = false;
        }
        s.compile_requested = false;
        s.last_compile_ok = Some(false);
        s.last_compile_ms = None;
        s.compile_started_at = None;
        s.clear_dirty();
        s.unverified_java = None;
        let _ = persist(root, s);
        status_window(root, s, &format!("编译请求失败：{e}"));
    }
    result
}

fn finalize_fast_success(
    p: &Project,
    root: &str,
    c: &Config,
    s: &mut State,
    files: &[String],
    elapsed_ms: u64,
    started_at: Option<u64>,
) -> Result<(), Error> {
    let diagnosis = match if c.build_tool == "mvn" && !files.is_empty() {
        diagnose_java_files(p, root, c, files)
    } else {
        Ok(TargetedDiagnosis { issues: Vec::new(), checked: Vec::new(), unverified_files: None })
    } {
        Ok(diagnosis) => diagnosis,
        Err(e) => {
            s.compile_requested = false;
            s.last_compile_ok = Some(false);
            s.last_compile_ms = None;
            s.unverified_java = None;
            s.abi_before.clear();
            s.abi_candidates.clear();
            if s.pending.is_empty() && s.pending_resources.is_empty() { s.clear_dirty(); }
            s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
            let text = format!("javac 增量编译后产物检查失败，已拦截宿主重定义与打包：{e}");
            set_ui_message(root, "error", &text);
            status_window(root, s, &text);
            host::refresh_view("modules");
            persist(root, s)?;
            return Ok(());
        }
    };
    if let Some(count) = diagnosis.unverified_files {
        s.unverified_java = Some(count);
        s.compile_requested = false;
        s.last_compile_ok = Some(false);
        s.last_compile_ms = None;
        s.abi_before.clear();
        s.abi_candidates.clear();
        if s.pending.is_empty() && s.pending_resources.is_empty() { s.clear_dirty(); }
        s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
        let text = format!(
            "javac 增量编译完成（耗时 {}），但本次批量改动（{} 个不同 Java 文件）超过逐项核验上限，未逐个读取/校验产物；已保留现有编译异常（{}），请手动点击「检查编译产物」确认；未触发自动重启/热重定义。",
            compile_duration_text(elapsed_ms),
            count,
            if s.compile_issues.is_empty() { "当前无记录异常".to_owned() } else { issue_summary(&s.compile_issues) },
        );
        set_ui_message(root, "error", &text);
        status_window(root, s, &text);
        host::refresh_view("modules");
        persist(root, s)?;
        return Ok(());
    }
    merge_targeted_issues(s, diagnosis, windows_fs(root));
    s.unverified_java = None;
    let found = s.compile_issues.clone();
    if !found.is_empty() {
        s.compile_requested = false;
        s.last_compile_ok = Some(false);
        s.last_compile_ms = None;
        s.abi_before.clear();
        s.abi_candidates.clear();
        if s.pending.is_empty() && s.pending_resources.is_empty() { s.clear_dirty(); }
        s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
        let text = format!(
            "javac 增量编译完成（耗时 {}），但发现编译产物异常：{}；已拦截宿主重定义与打包，请点击「一键修复」。",
            compile_duration_text(elapsed_ms),
            issue_summary(&found)
        );
        set_ui_message(root, "error", &text);
        status_window(root, s, &text);
        host::refresh_view("modules");
        persist(root, s)?;
        return Ok(());
    }
    s.compile_requested = false;
    s.last_compile_ok = Some(true);
    s.last_compile_ms = Some(elapsed_ms);
    s.last_compile_at = Some(now());
    s.record_compile_success_files(files, started_at);
    s.change_seq = s.change_seq.saturating_add(1);
    if s.pending.is_empty() && s.pending_resources.is_empty() { s.clear_dirty(); }
    if tracks_debug_jar(Some(p), root, c) {
        s.jar_stale = true;
        s.compile_seq = s.compile_seq.saturating_add(1);
    }
    persist(root, s)?;
    let elapsed_text = compile_duration_text(elapsed_ms);
    let change_msg = handoff_or_restart(Some(p), root, c, s, true);
    let shown = match &change_msg {
        Some(outcome) => outcome.message.clone(),
        None => format!("编译完成：javac 增量编译，耗时 {elapsed_text}，等待类生效。"),
    };
    status_window(
        root,
        s,
        &if change_msg.is_some() { shown.clone() } else { format!("javac 增量编译完成（耗时 {elapsed_text}，未启动 Maven）") },
    );
    set_ui_message(root, "info", &shown);
    if uses_managed_debug_jar(p, root, c) && s.app_running.is_none() {
        if let Err(e) = start_package(p, root, c, s, false) {
            host::notify(NotificationLevel::Warning, "Fat Jar 未能自动重打", &e.to_string());
        }
    }
    persist(root, s)?;
    Ok(())
}
pub(super) fn manual(p: &Project, c: &Config) -> Result<Option<String>, Error> {
    let root = p.root()?;
    let mut s = read(&root)?;
    if s.running.is_some() || s.compile_requested {
        return Ok(Some("编译正在进行中，已忽略重复点击；完成或失败后可再次编译。".into()));
    }
    start(p, &root, c, &mut s)?;
    let after = read(&root)?;
    if after.running.is_some() || after.compile_requested {
        Ok(Some("编译请求已受理，正在编译中…".into()))
    } else if after.last_compile_ok == Some(true) {
        let extra = after.last_compile_ms.map(|ms| format!("，耗时 {}", compile_duration_text(ms))).unwrap_or_default();
        if after.last_sync_only {
            let note = after.last_sync_note.clone().unwrap_or_else(|| "等待生效".into());
            Ok(Some(format!("同步完成{extra}（未启动 Maven）：{note}")))
        } else {
            Ok(Some(format!("编译完成{extra}：等待类生效。")))
        }
    } else {
        Ok(None)
    }
}

/// 用宿主 schedule 定时器实现末次防抖（文档 800ms / 保存 100ms 与单文件 FilesChanged 200ms，
/// 均低于宿主 250ms 下限，触发时必然已到截止时间 / 真实多文件批量 1200ms），
/// 不再在事件回调里 sleep/轮询编辑器。
/// 同一项目再次调度会覆盖旧定时器；调度仍保留触发事件的窗口归属，避免跨项目执行。
fn schedule_auto_compile(root: &str, s: &mut State, current: u64) -> Result<(), Error> {
    let changed_at = s.dirty_at.unwrap_or(current);
    let elapsed = current.saturating_sub(changed_at);
    // OpenIDEA schedule 只接受 250ms 起的间隔；100/200ms 档落到 250ms 时已超过自身截止时间，
    // 定时器回调不会因未到期再排一次 250ms。
    let remaining = s.idle_ms().saturating_sub(elapsed).max(250) as u32;
    let due_at = current.saturating_add(remaining as u64);
    let deadline = s.dirty_at.map(|at| at.saturating_add(s.idle_ms()));
    // 同一逻辑截止时间已有在途定时器且不会被推得更晚时，不重复重置宿主定时器。
    if s.timer_deadline == deadline {
        if let Some(existing) = s.timer_due_at {
            if existing > current && existing <= due_at {
                return Ok(());
            }
        }
    }
    host::schedule(&debounce_timer_id(root), remaining)?;
    s.timer_deadline = deadline;
    s.timer_due_at = Some(due_at);
    Ok(())
}

fn maybe_auto_compile(p: &Project, root: &str, c: &Config, s: &mut State) -> Result<(), Error> {
    maybe_auto_compile_with(p, root, c, s, false)
}

fn maybe_auto_compile_with(p: &Project, root: &str, c: &Config, s: &mut State, immediate: bool) -> Result<(), Error> {
    if !s.enabled || s.running.is_some() || s.dirty_at.is_none() { return Ok(()); }
    let current = now();
    let due = s.due(current);
    let fast_same_file = immediate && !due && s.single_file_fast_allowed(current);
    if due || fast_same_file {
        if fast_same_file {
            host::cancel_schedule(&debounce_timer_id(root));
        }
        start(p, root, c, s)
    } else {
        schedule_auto_compile(root, s, current)
    }
}

fn same_root(a: &str, b: &str) -> bool {
    canonical_root(a) == canonical_root(b)
}

fn candidate_roots(ctx_root: Option<&str>) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    let mut push = |root: String| {
        if !root.is_empty() && !roots.iter().any(|r| same_root(r, &root)) {
            roots.push(root);
        }
    };
    if let Some(root) = ctx_root { push(root.to_owned()); }
    if let Ok(list) = host::projects() {
        for p in list {
            if let Ok(root) = p.root() { push(root); }
        }
    }
    roots
}

fn is_configured(root: &str) -> bool {
    matches!(load(root), Ok(Some(_)))
}

fn start_claims(s: &State, started: &openidea_plugin::RunStarted) -> bool {
    match started.config.as_str() {
        "app" => {
            s.pending_run.as_deref() == Some(started.id.as_str())
                || (s.pending_run.as_deref() == Some("pending") && s.app_running.is_none())
                || s.app_running.as_deref() == Some(started.id.as_str())
        }
        "package" => s.package_running.as_deref() == Some(started.id.as_str()),
        "compile" => {
            s.running.as_deref() == Some(started.id.as_str())
                || (s.compile_requested && s.running.is_none())
        }
        "repair" | "repair-clean" => {
            s.running.as_deref() == Some(started.id.as_str())
                || (s.compile_requested && s.running.is_none() && !s.repair_modules.is_empty())
        }
        "javac" => {
            s.running.as_deref() == Some(started.id.as_str())
                || (s.compile_requested && s.running.is_none() && s.javac_module.is_some())
        }
        "deps" => {
            s.deps_running.as_deref() == Some(started.id.as_str())
                || (s.deps_running.as_deref() == Some("pending"))
        }
        _ => false,
    }
}

fn exit_claims(s: &State, done: &openidea_plugin::RunExited) -> bool {
    match done.config.as_str() {
        "package" => s.package_running.as_deref() == Some(done.id.as_str()),
        "app" => {
            s.app_running.as_deref() == Some(done.id.as_str())
                || s.pending_run.as_deref() == Some(done.id.as_str())
                || (s.pending_run.as_deref() == Some("pending") && s.app_running.is_none())
        }
        "compile" => s.running.as_deref() == Some(done.id.as_str()),
        "repair" | "repair-clean" => {
            s.running.as_deref() == Some(done.id.as_str())
                || (s.compile_requested && s.running.is_none() && !s.repair_modules.is_empty())
        }
        "javac" => s.running.as_deref() == Some(done.id.as_str()),
        "deps" => {
            s.deps_running.as_deref() == Some(done.id.as_str())
                || (s.deps_running.as_deref() == Some("pending"))
        }
        _ => false,
    }
}

fn resolve_started(roots: &[String], ctx_root: Option<&str>, started: &openidea_plugin::RunStarted) -> Option<String> {
    let mut claimed: Vec<String> = Vec::new();
    for root in roots {
        if !is_configured(root) { continue; }
        if let Ok(s) = read(root) {
            if start_claims(&s, started) { claimed.push(root.clone()); }
        }
    }
    if let Some(primary) = ctx_root {
        if claimed.iter().any(|r| same_root(r, primary)) {
            return Some(primary.to_owned());
        }
    }
    if claimed.len() == 1 {
        return claimed.pop();
    }
    if claimed.len() > 1 {
        // 多个项目都持有同一 id 且事件窗口不归属其中任何项目：不做跨项目猜测，避免误清。
        return None;
    }
    // 无明确占位时仅允许当前窗口项目承接宿主直接启动的运行配置（旧行为）。
    let primary = ctx_root?;
    if !is_configured(primary) { return None; }
    let s = read(primary).ok()?;
    match started.config.as_str() {
        "app" if s.app_running.is_none() || stale_tracking(&s) => Some(primary.to_owned()),
        "package" if s.package_running.is_none() || stale_tracking(&s) => Some(primary.to_owned()),
        "compile" if (s.compile_requested && s.running.is_none()) || (stale_tracking(&s) && s.running.is_some()) => Some(primary.to_owned()),
        "repair" | "repair-clean" if (s.compile_requested && s.running.is_none() && !s.repair_modules.is_empty()) || (stale_tracking(&s) && s.running.is_some()) => Some(primary.to_owned()),
        _ => None,
    }
}

fn resolve_exited(roots: &[String], ctx_root: Option<&str>, done: &openidea_plugin::RunExited) -> Option<String> {
    let mut claimed: Vec<String> = Vec::new();
    for root in roots {
        if !is_configured(root) { continue; }
        if let Ok(s) = read(root) {
            if exit_claims(&s, done) { claimed.push(root.clone()); }
        }
    }
    if let Some(primary) = ctx_root {
        if claimed.iter().any(|r| same_root(r, primary)) {
            return Some(primary.to_owned());
        }
    }
    if claimed.len() == 1 { claimed.pop() } else { None }
}

fn root_contains(root: &str, path: &str) -> bool {
    let root = canonical_root(root);
    let path = canonical_root(path);
    path == root || path.strip_prefix(&root).is_some_and(|rest| root.ends_with('/') || rest.starts_with('/'))
}

fn resolve_path_root(path: &str, ctx_root: Option<&str>, roots: &[String]) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for root in roots {
        if !root_contains(root, path) { continue; }
        let len = canonical_root(root).len();
        if best.as_ref().is_none_or(|(old, _)| len > *old) {
            best = Some((len, root.clone()));
        }
    }
    best.map(|(_, root)| root).or_else(|| ctx_root.map(str::to_owned))
}

fn notify_target(root: &str, ctx_matches: bool, level: NotificationLevel, title: &str, body: &str, actions: &[NotificationAction]) {
    if ctx_matches {
        let _ = host::notify_with_actions(level, title, body, actions);
    } else if let Some(p) = project_for_root(root) {
        let _ = p.notify(level, title, body, actions);
    }
}

fn process_started(root: &str, started: &openidea_plugin::RunStarted) -> Result<Option<String>, Error> {
    let Some(c) = load(root)? else { return Ok(None); };
    let mut s = read(root)?;
    if !c.enabled { s.pause(); }
    let mut detail: Option<String> = None;
    match started.config.as_str() {
        "app" => {
            let claimed = start_claims(&s, started);
            let stale_replace = s.app_running.as_deref().is_some_and(|old| old != started.id.as_str()) && stale_tracking(&s);
            let adopt_manual = s.app_running.is_none();
            if claimed || stale_replace || adopt_manual {
                let was_same = s.app_running.as_deref() == Some(started.id.as_str()) && s.pending_run.is_none();
                s.pending_run = None;
                s.app_running = Some(started.id.clone());
                s.last_run_ok = None;
                s.last_run_exit = None;
                s.mark_tracked();
                if !was_same {
                    set_ui_message(root, "info", "运行服务已启动。");
                }
                if c.enabled && matches!(c.engine.as_str(), "echo" | "debug") {
                    if let Some(p) = project_for_root(root) {
                        prewarm_resident_compiler(&p, root);
                    }
                }
                detail = Some("运行服务已启动".into());
            } else if s.app_running.as_deref() != Some(started.id.as_str()) {
                host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 忽略额外的 app 运行事件 {}", started.id));
            } else {
                s.mark_tracked();
                detail = Some("运行服务已启动".into());
            }
        }
        "package" => {
            if s.package_running.as_deref() == Some(started.id.as_str()) {
                s.mark_tracked();
            } else if s.package_running.is_none() || stale_tracking(&s) {
                // 手动从右上角启动打包时也要跟踪，避免插件重复拉起打包任务。
                s.package_running = Some(started.id.clone());
                s.package_seq = Some(s.compile_seq);
                s.start_after_package = false;
                s.mark_tracked();
                detail = Some("Fat Jar 正在后台打包".into());
            }
        }
        "compile" => {
            if s.running.as_deref() == Some(started.id.as_str()) {
                s.mark_tracked();
                detail = Some("正在编译；期间修改会在本次完成后补编译一次".into());
            } else if (s.compile_requested && s.running.is_none())
                || (stale_tracking(&s) && s.running.is_some())
            {
                s.running = Some(started.id.clone());
                s.compile_requested = false;
                s.compile_started_at.get_or_insert_with(now);
                s.mark_tracked();
                set_ui_message(root, "info", "编译已开始，正在编译…");
                detail = Some("正在编译；期间修改会在本次完成后补编译一次".into());
            } else if s.running.is_some() {
                host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 忽略额外的 compile 运行事件 {}", started.id));
            }
        }
        "repair" | "repair-clean" => {
            if s.running.as_deref() == Some(started.id.as_str()) {
                s.mark_tracked();
                detail = Some(if started.config == "repair-clean" { "正在受限模块级重建（Maven clean compile）".into() } else { "正在修复编译产物（Maven 串行）".into() });
            } else if (s.compile_requested && s.running.is_none() && !s.repair_modules.is_empty())
                || (stale_tracking(&s) && s.running.is_some())
            {
                s.running = Some(started.id.clone());
                s.compile_requested = false;
                s.compile_started_at.get_or_insert_with(now);
                s.mark_tracked();
                let clean = started.config == "repair-clean";
                set_ui_message(root, "info", if clean { "受限模块级重建已开始（Maven clean compile）…" } else { "修复编译已开始，正在串行编译…" });
                detail = Some(if clean { "正在受限模块级重建（Maven clean compile）".into() } else { "正在修复编译产物（Maven 串行）".into() });
            } else if s.running.is_some() {
                host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 忽略额外的 repair 运行事件 {}", started.id));
            }
        }
        "javac" => {
            if s.running.as_deref() == Some(started.id.as_str()) {
                s.mark_tracked();
                detail = Some("正在后台快速编译（javac）".into());
            } else if (s.compile_requested && s.running.is_none() && s.javac_module.is_some())
                || (stale_tracking(&s) && s.running.is_some())
            {
                s.running = Some(started.id.clone());
                s.compile_requested = false;
                s.compile_started_at.get_or_insert_with(now);
                s.mark_tracked();
                set_ui_message(root, "info", "后台快速编译（javac）已开始…");
                detail = Some("正在后台快速编译（javac）".into());
            } else if s.running.is_some() {
                host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 忽略额外的 javac 运行事件 {}", started.id));
            }
        }
        "deps" => {
            if s.deps_running.as_deref() == Some(started.id.as_str()) {
                s.mark_tracked();
                detail = Some("正在后台生成启动模块 Maven 运行时依赖".into());
            } else if s.deps_running.is_some() || stale_tracking(&s) {
                s.deps_running = Some(started.id.clone());
                s.mark_tracked();
                detail = Some("正在后台生成启动模块 Maven 运行时依赖".into());
            }
        }
        _ => {}
    }
    if started.config == "app" && s.app_running.as_deref() == Some(started.id.as_str()) {
        let project = project_for_root(root);
        if let Some(note) = check_running_stale_jar(project.as_ref(), root, &c, &mut s) {
            set_ui_message(root, "info", &note);
            detail = Some("运行服务已启动（注意：运行的是旧 JAR）".into());
        }
    }
    persist(root, &s)?;
    Ok(detail)
}

fn process_exited(root: &str, done: &openidea_plugin::RunExited, ctx_matches: bool) -> Result<Option<String>, Error> {
    let Some(c) = load(root)? else { return Ok(None); };
    let mut s = read(root)?;
    if !c.enabled { s.pause(); }
    let p = project_for_root(root);
    let mut detail: Option<String> = None;
    if done.config == "deps" && exit_claims(&s, done) {
        let key_req = s.deps_key.take();
        let start_after = s.deps_start_after;
        let main_class = s.deps_main_class.take().unwrap_or_default();
        s.deps_running = None;
        s.deps_start_after = false;
        let ok_exit = done.status == Some(0) && !done.killed;
        let current_key = p.as_ref().map(|p| exploded::fingerprint(p, root, &c)).unwrap_or_default();
        let stale = key_req.as_deref() != Some(current_key.as_str());
        let mut failure: Option<String> = None;
        let mut generated = false;
        if !ok_exit {
            failure = Some(deps_failure_text(done.status, "Maven 依赖生成命令失败"));
        } else if stale {
            failure = Some("启动依赖缓存生成期间配置/POM/JDK/启动模块已变化，过期任务结果已丢弃；请重新点击「运行服务」重试。".into());
        } else if main_class.is_empty() {
            failure = Some(deps_failure_text(done.status, "无法确定启动主类"));
        } else if let Some(p) = p.as_ref() {
            match exploded::collect_deps_output(p, root, &c) {
                Ok(deps_cp) => {
                    let meta = exploded::Meta { key: current_key.clone(), main_class: main_class.clone() };
                    let write_result = exploded::write_meta(p, &meta).and_then(|_| {
                        let agent = global_agent(root, &c)?;
                        let jvm = crate::compose_jvm_args(root, &c);
                        exploded::write_exploded_argfile(p, root, &c, &agent, &jvm, &main_class, &c.app_args, &deps_cp).map(|_| ())
                    });
                    match write_result {
                        Ok(()) => {
                            fast::invalidate(root);
                            generated = true;
                        }
                        Err(e) => failure = Some(deps_failure_text(done.status, &e.to_string())),
                    }
                }
                Err(e) => failure = Some(deps_failure_text(done.status, &e.to_string())),
            }
        } else {
            failure = Some(deps_failure_text(done.status, "项目窗口不可用"));
        }
        if let Some(text) = failure {
            s.last_run_ok = Some(false);
            s.last_run_exit = Some(RunExit::NotStarted);
            s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
            persist(root, &s)?;
            set_ui_message(root, "error", &text);
            status_window(root, &s, &text);
            host::refresh_view("modules");
            notify_target(root, ctx_matches, NotificationLevel::Error, "启动依赖生成失败", &text, &[NotificationAction::new("重新运行", "run")]);
            return Ok(Some(text));
        }
        // 先落盘清除依赖忙态，避免后续 mark_run_pending/启动流程读到旧状态再写回。
        persist(root, &s)?;
        if generated {
            let mut text = "启动模块运行时依赖已生成，Exploded Classpath 缓存就绪。".to_owned();
            if start_after && ctx_matches {
                if let Some(message) = run_blocked(root, false)? {
                    text = message;
                    set_ui_message(root, "info", &text);
                } else if let Some(message) = mark_run_pending(root)? {
                    text = message;
                    set_ui_message(root, "info", &text);
                } else {
                    match host::start_run("app", &[], app_debug(&c)) {
                        Ok(id) => {
                            confirm_run_pending(root, &id)?;
                            text = "运行时依赖已生成，已请求启动服务一次（Exploded Classpath）。".into();
                            set_ui_message(root, "info", &text);
                        }
                        Err(e) => {
                            let err_text = app_start_error(root, &c, "依赖已生成但启动服务请求失败", &e);
                            let _ = run_request_failed(root, &e.to_string());
                            set_ui_message(root, "error", &err_text);
                            text = err_text;
                        }
                    }
                }
            } else if start_after {
                let err_text = "窗口已切换或关闭，依赖已生成但未自动启动；请回到该项目重新点击「运行服务」。".to_owned();
                s.last_run_ok = Some(false);
                s.last_run_exit = Some(RunExit::NotStarted);
                set_ui_message(root, "error", &err_text);
                text = err_text;
            } else {
                set_ui_message(root, "info", &text);
            }
            s = read(root)?;
            s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
            persist(root, &s)?;
            status_window(root, &s, &text);
            host::refresh_view("modules");
            return Ok(Some(text));
        }
        return Ok(detail);
    }
    if done.config == "javac" && exit_claims(&s, done) {
        s.finished(&done.id);
        s.compile_requested = false;
        let ok_exit = done.status == Some(0) && !done.killed;
        let files = std::mem::take(&mut s.javac_files);
        let module = s.javac_module.take();
        s.javac_args.clear();
        let baseline = std::mem::take(&mut s.compile_baseline);
        let verified = ok_exit && p.as_ref().zip(module.as_deref()).is_some_and(|(p, module)| {
            fast::verify_outputs_with_baseline(p, module, &files, &baseline)
        });
        if verified {
            let p = p.as_ref().unwrap();
            let started_at = s.compile_started_at.take();
            let elapsed_ms = started_at.map(|t| now().saturating_sub(t)).unwrap_or(0);
            if s.inflight_active {
                s.inflight_pending.clear();
                s.inflight_resources.clear();
                s.inflight_active = false;
            }
            finalize_fast_success(p, root, &c, &mut s, &files, elapsed_ms, started_at)?;
            if s.dirty_at.is_some() {
                schedule_auto_compile(root, &mut s, now())?;
            }
            s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
            persist(root, &s)?;
            detail = Some("后台 javac 增量编译完成".into());
            return Ok(detail);
        }
        // javac 失败/产物未就绪：只回退一次后台 Maven 编译；当前在途改动并回后提交。
        s.compile_baseline = baseline;
        host::log(openidea_plugin::LogLevel::Warn, "Echo Hot Reload: 后台 javac 未成功，回退一次 Maven 编译");
        if s.inflight_active {
            s.pending.extend(std::mem::take(&mut s.inflight_pending));
            s.pending_resources.extend(std::mem::take(&mut s.inflight_resources));
            s.inflight_active = false;
        }
        s.inflight_pending = std::mem::take(&mut s.pending);
        s.inflight_resources = std::mem::take(&mut s.pending_resources);
        s.inflight_active = true;
        match host::start_run("compile", &[], false) {
            Ok(id) => {
                s.started(id);
                s.compile_requested = false;
                s.mark_tracked();
                persist(root, &s)?;
                status_window(root, &s, "javac 未成功，已回退 Maven 编译");
                detail = Some("javac 未成功，已回退 Maven 编译".into());
                return Ok(detail);
            }
            Err(e) => {
                if s.inflight_active {
                    s.pending.extend(std::mem::take(&mut s.inflight_pending));
                    s.pending_resources.extend(std::mem::take(&mut s.inflight_resources));
                    s.inflight_active = false;
                }
                s.last_compile_ok = Some(false);
                s.last_compile_ms = None;
                s.compile_started_at = None;
                s.clear_dirty();
                s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
                let text = format!("javac 回退 Maven 编译启动失败：{e}");
                set_ui_message(root, "error", &text);
                status_window(root, &s, &text);
                persist(root, &s)?;
                notify_target(root, ctx_matches, NotificationLevel::Error, "编译失败", &text, &[NotificationAction::new("重新编译", "compile")]);
                return Ok(Some(text));
            }
        }
    }
    if done.config == "package" && exit_claims(&s, done) {
        let ok = done.status == Some(0) && !done.killed;
        s.package_running = None;
        let current = s.package_seq.take() == Some(s.compile_seq);
        let target_ok = ok && current && debug_jar_exists(p.as_ref(), root, &c);
        if ok && current && target_ok { s.jar_stale = false; }
        if !ok {
            s.start_after_package = false;
            s.jar_stale = true;
            let status = done.status.map(|v| v.to_string()).unwrap_or_else(|| "未知".into());
            let target = debug_jar_display_paths(p.as_ref(), root, &c);
            let text = match redefined::running_agent_pid(root) {
                Some(pid) => format!(
                    "Fat Jar 打包失败（退出状态 {status}）：检测到旧服务 PID {pid} 仍在运行，目标 JAR 可能被占用（Windows 无法覆盖），请先停止旧服务再重试：{target}。"
                ),
                None => format!(
                    "Fat Jar 打包失败（退出状态 {status}）；目标文件未生成：{target}。请查看 Run 输出后重试。"
                ),
            };
            set_ui_message(root, "error", &text);
            detail = Some(text.clone());
            notify_target(root, ctx_matches, NotificationLevel::Error, "Fat Jar 打包失败", &text, &[NotificationAction::new("重新运行", "run")]);
        } else if !current {
            s.jar_stale = true;
            set_ui_message(root, "info", "打包期间又有新的编译结果，正在继续重打 Fat Jar。");
            detail = Some("Fat Jar 正在继续重打".into());
        } else if !target_ok {
            s.start_after_package = false;
            s.jar_stale = true;
            let text = format!(
                "Fat Jar 打包命令退出 0，但目标文件仍不存在：{}；未启动服务。请检查 Maven 打包配置后重试。",
                debug_jar_display_paths(p.as_ref(), root, &c)
            );
            set_ui_message(root, "error", &text);
            detail = Some(text.clone());
            notify_target(root, ctx_matches, NotificationLevel::Error, "Fat Jar 打包失败", &text, &[NotificationAction::new("重新运行", "run")]);
        } else {
            set_ui_message(root, "info", "Fat Jar 已更新；下次调试启动使用最新 classes。");
            detail = Some("Fat Jar 已更新".into());
        }
        let managed_launch = p.as_ref().map_or(uses_debug_jar(&c), |p| uses_managed_debug_jar(p, root, &c));
        let need_more = ok && !current && s.jar_stale && managed_launch && s.app_running.is_none();
        let autostart = ok && current && target_ok && s.start_after_package && s.app_running.is_none() && !need_more;
        if autostart { s.start_after_package = false; }
        s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
        persist(root, &s)?;
        if need_more {
            if ctx_matches {
                if let Some(p) = p.as_ref() {
                    match start_package(p, root, &c, &mut s, false) {
                        Ok(_) => detail = Some("Fat Jar 正在后台重打".into()),
                        Err(e) => notify_target(root, true, NotificationLevel::Warning, "Fat Jar 未能继续重打", &e.to_string(), &[]),
                    }
                }
            } else {
                notify_target(root, false, NotificationLevel::Warning, "Fat Jar 未能继续重打", "窗口已切换或关闭，请在项目窗口重新编译。", &[]);
            }
        } else if autostart {
            if ctx_matches {
                match host::start_run("app", &[], app_debug(&c)) {
                    Ok(id) => {
                        s.pending_run = Some(id);
                        s.last_run_ok = None;
                        s.last_run_exit = None;
                        s.mark_tracked();
                        persist(root, &s)?;
                        set_ui_message(root, "info", "Fat Jar 已更新，正在启动服务…");
                        detail = Some("Fat Jar 已更新，已请求启动服务".into());
                    }
                    Err(e) => {
                        s.last_run_ok = Some(false);
                        s.last_run_exit = Some(RunExit::NotStarted);
                        let text = app_start_error(root, &c, "自动启动失败", &e);
                        set_ui_message(root, "error", &text);
                        detail = Some(text.clone());
                        persist(root, &s)?;
                        notify_target(root, true, NotificationLevel::Error, "自动启动失败", &e.to_string(), &[NotificationAction::new("重新运行", "run")]);
                    }
                }
            } else {
                s.last_run_ok = Some(false);
                s.last_run_exit = Some(RunExit::NotStarted);
                let text = "窗口已切换或关闭，未自动启动；请回到该项目重新点击运行服务。";
                set_ui_message(root, "error", text);
                detail = Some(text.into());
                s.tracked_by = None;
                persist(root, &s)?;
                notify_target(root, false, NotificationLevel::Error, "未自动启动服务", text, &[NotificationAction::new("重新运行", "run")]);
            }
        }
        return Ok(detail);
    }
    if done.config == "app" && exit_claims(&s, done) {
        let was_running = s.app_running.as_deref() == Some(done.id.as_str());
        let was_pending = s.pending_run.as_deref() == Some(done.id.as_str())
            || (s.pending_run.as_deref() == Some("pending") && s.app_running.is_none());
        if was_running { s.app_running = None; }
        if was_pending { s.pending_run = None; }
        let ok = done.status == Some(0) && !done.killed;
        s.last_run_ok = Some(ok);
        s.last_run_exit = Some(if done.killed {
            RunExit::Killed
        } else {
            match done.status {
                Some(code) => RunExit::Code(code),
                None => RunExit::Unknown,
            }
        });
        if done.killed {
            set_ui_message(root, "info", "运行服务已停止。");
            detail = Some("运行服务已停止".into());
        } else if ok {
            set_ui_message(root, "info", "运行服务已结束（退出码 0）。");
            detail = Some("运行服务已结束（退出码 0）".into());
        } else {
            let text = match done.status {
                Some(code) => format!("运行服务异常退出，启动失败（退出码 {code}）；请到 Debug 控制台查看输出后重试。"),
                None => "运行服务异常退出，启动失败（退出码未知，宿主未返回退出码）；请到 Debug 控制台查看输出后重试。".into(),
            };
            set_ui_message(root, "error", &text);
            detail = Some(text.clone());
            notify_target(root, ctx_matches, NotificationLevel::Error, "运行服务启动失败", &text, &[NotificationAction::new("重新运行", "run")]);
        }
        s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
        persist(root, &s)?;
        if let Some(p) = p.as_ref() {
            if uses_debug_jar(&c) && !matches!(super::launch_mode(p, root, &c), Ok(super::LaunchMode::Exploded { .. }) | Ok(super::LaunchMode::NeedsDeps { .. }))
                && s.app_running.is_none() && s.package_running.is_none() {
                if needs_package(p, root, &c, &s) && ctx_matches {
                    if let Err(e) = start_package(p, root, &c, &mut s, false) {
                        notify_target(root, true, NotificationLevel::Warning, "Fat Jar 未能自动重打", &e.to_string(), &[]);
                    } else {
                        detail = Some("Fat Jar 正在后台重打".into());
                    }
                }
            }
        }
        return Ok(detail);
    }
    if (done.config == "repair" || done.config == "repair-clean") && exit_claims(&s, done) {
        s.finished(&done.id);
        s.compile_requested = false;
        let ok_exit = done.status == Some(0) && !done.killed;
        if done.config == "repair-clean" {
            let mods = s.repair_modules.clone();
            s.repair_clean = false;
            if ok_exit {
                let args = repair_extra_args(&mods);
                match host::start_run("repair", &args, false) {
                    Ok(id) => {
                        s.started(id);
                        s.compile_requested = false;
                        s.mark_tracked();
                        set_ui_message(root, "info", "迁包模块清理完成，正在用普通 -pl 异常模块 -am 重新编译（含依赖）…");
                        status_window(root, &s, "正在重新编译异常模块及其依赖（Maven 串行）");
                        host::refresh_view("modules");
                        detail = Some("迁包模块清理完成，正在重新编译含依赖的异常模块".into());
                        persist(root, &s)?;
                        return Ok(detail);
                    }
                    Err(e) => {
                        let mods = std::mem::take(&mut s.repair_modules);
                        if let Some(p) = p.as_ref() {
                            restore_maven_status(p, &mods);
                        }
                        s.last_compile_ok = Some(false);
                        s.last_compile_ms = None;
                        s.compile_started_at = None;
                        let message = format!("迁包模块已清理，但普通重新编译启动失败：{e}；旧 class 已备份，可点击「一键修复」重试。");
                        set_ui_message(root, "error", &message);
                        status_window(root, &s, &message);
                        detail = Some("迁包模块已清理，但重新编译启动失败".into());
                        notify_target(root, ctx_matches, NotificationLevel::Error, "受限模块清理后重新编译失败", &message, &[NotificationAction::new("重试修复", "compile-repair")]);
                        s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
                        persist(root, &s)?;
                        return Ok(detail);
                    }
                }
            } else {
                let mods = std::mem::take(&mut s.repair_modules);
                if let Some(p) = p.as_ref() {
                    restore_maven_status(p, &mods);
                }
                s.last_compile_ok = Some(false);
                s.last_compile_ms = None;
                s.compile_started_at = None;
                let status = done.status.map(|v| v.to_string()).unwrap_or_else(|| "未知".into());
                let message = format!("受限模块清理失败：Maven 退出状态 {status}；旧 class 已备份，可点击「一键修复」重试。");
                set_ui_message(root, "error", &message);
                status_window(root, &s, &message);
                detail = Some(format!("受限模块清理失败：Maven 退出状态 {status}；可重试"));
                notify_target(root, ctx_matches, NotificationLevel::Error, "受限模块清理失败", &message, &[NotificationAction::new("重试修复", "compile-repair")]);
                s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
                persist(root, &s)?;
                return Ok(detail);
            }
        }
        let mods = std::mem::take(&mut s.repair_modules);
        s.repair_clean = false;
        let elapsed_ms = s.compile_started_at.take().map(|t| now().saturating_sub(t)).unwrap_or(0);
        let mut repair_check_error: Option<String> = None;
        let issues_after = if ok_exit {
            match (p.as_ref(), c.build_tool.as_str()) {
                (Some(p), "mvn") if !mods.is_empty() => match diagnose(p, root, &c, Some(mods.as_slice())) {
                    Ok(found) => found,
                    Err(e) => {
                        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 修复后产物复检失败：{e}"));
                        repair_check_error = Some(e.to_string());
                        Vec::new()
                    }
                },
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let fixed = ok_exit && repair_check_error.is_none() && issues_after.is_empty();
        if fixed {
            s.compile_issues.retain(|i| !mods.iter().any(|m| m == &i.module));
            s.compile_issues.sort_by(|a, b| a.module.cmp(&b.module));
            s.last_compile_ok = Some(true);
            s.last_compile_ms = Some(elapsed_ms);
            s.last_compile_at = Some(now());
            s.last_single_file = None;
            if s.dirty_at.is_none() {
                s.pending.clear();
            }
            if tracks_debug_jar(p.as_ref(), root, &c) {
                s.jar_stale = true;
                s.compile_seq = s.compile_seq.saturating_add(1);
            }
            let text = format!("修复完成（耗时 {}），复检通过：{} 个模块已恢复 class。", compile_duration_text(elapsed_ms), mods.len());
            set_ui_message(root, "info", &text);
            detail = Some(format!("修复完成（耗时 {}），复检通过", compile_duration_text(elapsed_ms)));
            if ctx_matches && s.dirty_at.is_none() {
                hand_off_to_host(root, &c, &mut s);
            }
        } else {
            if ok_exit {
                merge_module_issues(&mut s, &mods, issues_after.clone());
            }
            let failed_modules: Vec<String> = if ok_exit {
                issues_after.iter().map(|i| i.module.clone()).collect()
            } else {
                mods.clone()
            };
            if let Some(p) = p.as_ref() {
                restore_maven_status(p, &failed_modules);
            }
            s.last_compile_ok = Some(false);
            s.last_compile_ms = None;
            let reason = if !ok_exit {
                format!("Maven 退出状态 {}", done.status.map(|v| v.to_string()).unwrap_or_else(|| "未知".into()))
            } else if let Some(e) = repair_check_error {
                format!("复检失败：{e}")
            } else if !issues_after.is_empty() {
                issue_summary(&issues_after)
            } else {
                "复检未通过".into()
            };
            let text = format!("修复失败：{reason}；原增量状态已恢复，可点击「一键修复」重试。");
            set_ui_message(root, "error", &text);
            detail = Some(format!("修复失败：{reason}；可重试"));
            notify_target(root, ctx_matches, NotificationLevel::Error, "修复编译产物失败", &text, &[NotificationAction::new("重试修复", "compile-repair")]);
        }
        s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
        persist(root, &s)?;
        // 复核通过后立即重打启动 JAR，避免继续复用包含旧 class 的脏包。
        if fixed && ctx_matches {
            if let Some(p) = p.as_ref() {
                if uses_managed_debug_jar(p, root, &c) && s.app_running.is_none() && s.package_running.is_none()
                    && needs_package(p, root, &c, &s)
                {
                    match start_package(p, root, &c, &mut s, false) {
                        Ok(true) => detail = Some("修复完成，Fat Jar 正在后台重打".into()),
                        Ok(false) => {}
                        Err(e) => notify_target(root, true, NotificationLevel::Warning, "Fat Jar 未能自动重打", &e.to_string(), &[]),
                    }
                }
            }
        }
        // 修复期间保存的改动不丢弃：等待空闲后合并为一次后续编译。
        if fixed && ctx_matches && c.enabled && s.dirty_at.is_some() {
            if let Some(p) = p.as_ref() {
                if s.due(now()) { start(p, root, &c, &mut s)?; }
            }
        }
        return Ok(detail);
    }
    if done.config == "compile" && exit_claims(&s, done) {
        s.finished(&done.id);
        s.compile_requested = false;
        let exit_ok = done.status == Some(0) && !done.killed;
        let captured_unverified = s.unverified_java;
        let compile_baseline = std::mem::take(&mut s.compile_baseline);
        // 编译退出只复检本次在途改动命中的模块，避免每次编译都全仓扫描；
        // 未命中的既有异常保留，完整复检交给显式「检查编译产物」/修复入口。
        let mut check_error: Option<String> = None;
        let mut unverified_count: Option<usize> = None;
        if exit_ok && c.build_tool == "mvn" {
            if let Some(p) = p.as_ref() {
                if s.inflight_active {
                    let changed_java: Vec<String> = s
                        .inflight_pending
                        .iter()
                        .filter(|path| path.replace('\\', "/").ends_with(".java"))
                        .cloned()
                        .collect();
                    if !changed_java.is_empty() {
                        match diagnose_java_files_with_baseline(p, root, &c, &changed_java, &compile_baseline) {
                            Ok(diagnosis) => {
                                if let Some(count) = diagnosis.unverified_files {
                                    unverified_count = Some(count);
                                } else {
                                    merge_targeted_issues(&mut s, diagnosis, windows_fs(root));
                                }
                            }
                            Err(e) => {
                                host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 编译产物目标检查失败：{e}"));
                                check_error = Some(e.to_string());
                            }
                        }
                    }
                }
            }
        }
        let unverified = if exit_ok { unverified_count.or(captured_unverified) } else { None };
        let issues = s.compile_issues.clone();
        let ok = exit_ok && check_error.is_none() && unverified.is_none() && issues.is_empty();
        s.last_compile_ok = Some(ok);
        let started_at = s.compile_started_at.take();
        let elapsed_ms = started_at.map(|t| now().saturating_sub(t)).unwrap_or(0);
        let compiled_files: Vec<String> = if s.inflight_active {
            s.inflight_pending.iter().cloned().collect()
        } else {
            s.pending.iter().cloned().collect()
        };
        s.last_compile_ms = ok.then_some(elapsed_ms);
        if let Some(count) = unverified {
            s.unverified_java = Some(count);
            // 编译命令已成功提交本次在途快照，但未逐项核验；清掉在途快照，保留编译期间新到的改动。
            if s.inflight_active {
                s.inflight_pending.clear();
                s.inflight_resources.clear();
                s.inflight_active = false;
            } else {
                s.pending.clear();
                s.pending_resources.clear();
            }
            s.abi_before.clear();
            s.abi_candidates.clear();
            if tracks_debug_jar(p.as_ref(), root, &c) {
                s.jar_stale = true;
                s.compile_seq = s.compile_seq.saturating_add(1);
            }
        } else if ok {
            s.unverified_java = None;
            s.last_compile_at = Some(now());
            s.record_compile_success_files(&compiled_files, started_at);
            // pending 只保留本次编译开始后新到达的改动；在途快照已由 analyze_changes 消费。
            if s.inflight_active {
                s.inflight_pending.clear();
            } else {
                s.pending.clear();
            }
            s.change_seq = s.change_seq.saturating_add(1);
            if tracks_debug_jar(p.as_ref(), root, &c) {
                s.jar_stale = true;
                s.compile_seq = s.compile_seq.saturating_add(1);
            }
        } else if s.inflight_active {
            s.unverified_java = None;
            // 编译失败时把本次提交的改动并回 pending，保留手动重试所需源码清单。
            s.pending.extend(std::mem::take(&mut s.inflight_pending));
            s.pending_resources.extend(std::mem::take(&mut s.inflight_resources));
            s.inflight_active = false;
        } else {
            s.unverified_java = None;
        }
        if ok {
            let change_msg = handoff_or_restart(p.as_ref(), root, &c, &mut s, ctx_matches);
            let text = match &change_msg {
                Some(outcome) => outcome.message.clone(),
                None => format!("完成时间：{} · 耗时：{}；等待类生效。", compile_time_text(s.last_compile_at), compile_duration_text(elapsed_ms)),
            };
            set_ui_message(root, "info", &if change_msg.is_some() { text.clone() } else { format!("编译完成：{text}") });
            detail = Some(match &change_msg {
                Some(outcome) if outcome.kind == HandoffKind::MapperRefresh => "Mapper XML 变更，已请求自动刷新/可手动重试".into(),
                Some(outcome) if outcome.kind == HandoffKind::AgentStructural => "结构变更，以 Agent 回执为准".into(),
                Some(_) => "结构/资源变更，已跳过热更新，服务未停止".into(),
                None => format!("编译完成（耗时 {}）", compile_duration_text(elapsed_ms)),
            });
            if change_msg.is_none() && !ctx_matches {
                notify_target(root, false, NotificationLevel::Warning, "编译完成", "窗口已切换或关闭，请回到该项目重新编译以触发宿主重定义。", &[NotificationAction::new("重新编译", "compile")]);
            }
            let managed_launch = p.as_ref().is_some_and(|p| uses_debug_jar(&c) && !matches!(super::launch_mode(p, root, &c), Ok(super::LaunchMode::Exploded { .. }) | Ok(super::LaunchMode::NeedsDeps { .. })));
            if managed_launch && s.app_running.is_none() && s.package_running.is_none() {
                if ctx_matches {
                    if let Some(p) = p.as_ref() {
                        if let Err(e) = start_package(p, root, &c, &mut s, false) {
                            notify_target(root, true, NotificationLevel::Warning, "Fat Jar 未能自动重打", &e.to_string(), &[]);
                        } else {
                            detail = Some("Fat Jar 正在后台重打".into());
                        }
                    }
                }
            }
        } else {
            let text = if let Some(count) = unverified {
                format!(
                    "编译命令退出 0（耗时 {}），但本次批量改动（{} 个不同 Java 文件）超过逐项核验上限，未逐个读取/校验产物；已保留现有编译异常（{}），请手动点击「检查编译产物」确认；未触发自动重启/热重定义。",
                    compile_duration_text(elapsed_ms),
                    count,
                    if issues.is_empty() { "当前无记录异常".to_owned() } else { issue_summary(&issues) },
                )
            } else if let Some(err) = &check_error {
                format!("编译命令退出 0，但目标产物复检失败：{err}；请点击「检查编译产物」或「一键修复」。")
            } else if exit_ok {
                format!("编译命令退出 0，但目标产物校验失败：{}；请点击「一键修复」。", issue_summary(&issues))
            } else if issues.is_empty() {
                "编译失败或已停止，请查看 Run 输出后重试。".to_owned()
            } else {
                format!("编译失败或已停止，并检测到产物异常：{}；可一键修复。", issue_summary(&issues))
            };
            set_ui_message(root, "error", &text);
            detail = Some(text.clone());
            if unverified.is_some() {
                notify_target(root, ctx_matches, NotificationLevel::Warning, "批量改动待手动检查", &text, &[NotificationAction::new("检查编译产物", "compile-check")]);
            } else {
                notify_target(root, ctx_matches, NotificationLevel::Error, "编译失败", &text, &[NotificationAction::new("重新编译", "compile")]);
            }
        }
        s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
        persist(root, &s)?;
        // Manual queued builds also work while automatic compilation is paused.
        if ctx_matches && c.enabled && !s.enabled && s.dirty_at.take().is_some() {
            if let Some(p) = p.as_ref() { start(p, root, &c, &mut s)?; }
        }
        return Ok(detail);
    }
    s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
    persist(root, &s)?;
    Ok(detail)
}

fn handle_timer(id: &str, ctx: &Invocation, ctx_root: Option<&str>, roots: &[String]) -> Result<Option<String>, Error> {
    let mut reload_matched: Vec<String> = Vec::new();
    let mut debounce_matched: Vec<String> = Vec::new();
    let mut compiler_matched: Vec<String> = Vec::new();
    for root in roots {
        if reload_timer_id(root) == id {
            if let Ok(s) = read(root) {
                if s.reload_pending {
                    reload_matched.push(root.clone());
                }
            }
        }
        if debounce_timer_id(root) == id {
            debounce_matched.push(root.clone());
        }
        if compiler::poll_timer_id(root) == id {
            compiler_matched.push(root.clone());
        }
    }
    let mut timer_detail: Option<String> = None;
    for root in compiler_matched {
        if let Some(detail) = handle_compiler_timer(&root, ctx_root)? {
            timer_detail = Some(detail);
        }
    }
    for root in reload_matched {
        let Some(c) = load(&root)? else { continue; };
        let mut s = read(&root)?;
        if !s.reload_pending || reload_timer_id(&root) != id { continue; }
        let matches_window = ctx_root.is_some_and(|r| same_root(r, &root));
        if c.engine == "debug" && matches_window {
            match host::execute_command("debug.reloadChangedClasses", None) {
                Ok(_) => {
                    s.reload_pending = false;
                    s.last_handoff_at = Some(now());
                    persist(&root, &s)?;
                    status_window(&root, &s, "已请求宿主重定义类");
                    timer_detail = Some("已请求宿主重定义类".into());
                }
                Err(e) => {
                    s.reload_pending = false;
                    // 命令未提交成功，清除交接时间，避免迟到的重定义事件误算耗时。
                    s.last_handoff_at = None;
                    persist(&root, &s)?;
                    let reason = format!("宿主热重定义未触发：{e}");
                    let message = reload_failed(&root, &reason).ok().flatten();
                    let body = message.unwrap_or_else(|| format!("{reason}；服务未停止，请确认调试会话后重新编译重试。"));
                    notify_target(&root, true, NotificationLevel::Warning, "宿主热重定义未触发", &body, &[NotificationAction::new("重新编译", "compile")]);
                    timer_detail = Some(body);
                }
            }
        } else {
            s.reload_pending = false;
            persist(&root, &s)?;
            if c.engine == "debug" {
                notify_target(&root, false, NotificationLevel::Warning, "宿主热重定义未触发", "窗口已切换或关闭，请回到该项目重新编译。", &[NotificationAction::new("重新编译", "compile")]);
            } else if matches_window {
                status_window(&root, &s, "已请求宿主重定义类");
            }
        }
    }
    for root in debounce_matched {
        let Some(p) = project_for_root(&root) else { continue; };
        let Some(c) = load(&root)? else { continue; };
        let mut s = read(&root)?;
        if !s.enabled || s.running.is_some() || s.dirty_at.is_none() { continue; }
        let matches_window = ctx_root.is_some_and(|r| same_root(r, &root));
        if !matches_window {
            // 定时器窗口已切换到其他项目：不把 A 项目的自动编译启动到 B 窗口，保留待编译状态。
            host::log(openidea_plugin::LogLevel::Warn, "Echo Hot Reload: 自动编译定时器窗口归属不匹配，已保留待编译改动");
            continue;
        }
        if s.due(now()) {
            if let Err(e) = start(&p, &root, &c, &mut s) {
                s.clear_dirty();
                s.compile_requested = false;
                s.compile_started_at = None;
                s.last_compile_ok = Some(false);
                s.last_compile_ms = None;
                s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
                let _ = persist(&root, &s);
                status_window(&root, &s, &format!("上次启动编译失败：{e}"));
                set_ui_message(&root, "error", &format!("上次启动编译失败：{e}"));
                return Err(e);
            }
        } else {
            schedule_auto_compile(&root, &mut s, now())?;
        }
    }
    let _ = ctx;
    Ok(timer_detail)
}

/// 非阻塞轮询项目常驻 javac：匹配序号的结果复用现有 javac 完成校验/回退流程；
/// 进程不可用时明确回退原后台 javac 一次，不循环重启，也不在回调内同步等待。
fn handle_compiler_timer(root: &str, ctx_root: Option<&str>) -> Result<Option<String>, Error> {
    let outcome = compiler::poll(root, now());
    process_compiler_outcome(root, outcome, ctx_root)
}

fn process_compiler_outcome(
    root: &str,
    outcome: compiler::PollOutcome,
    ctx_root: Option<&str>,
) -> Result<Option<String>, Error> {
    let matches = ctx_root.is_some_and(|r| same_root(r, root));
    match outcome {
        compiler::PollOutcome::Idle | compiler::PollOutcome::Pending => Ok(None),
        compiler::PollOutcome::Done { seq, exit, diag } => {
            let Some(c) = load(root)? else {
                compiler::release_now(root);
                return Ok(None);
            };
            let expected = format!("javac-server:{seq}");
            let mut s = read(root)?;
            if s.running.as_deref() != Some(expected.as_str()) {
                return Ok(None);
            }
            s.last_compiler_diag = Some(diag.readable());
            persist(root, &s)?;
            let done = openidea_plugin::RunExited {
                id: expected,
                config: "javac".into(),
                status: Some(exit),
                killed: false,
            };
            let _ = c;
            process_exited(root, &done, matches)
        }
        compiler::PollOutcome::Unavailable { seq, reason } => {
            let Some(_c) = load(root)? else {
                compiler::release_now(root);
                return Ok(None);
            };
            let mut s = read(root)?;
            if !s.running.as_deref().is_some_and(|id| id.starts_with("javac-server:")) {
                return Ok(None);
            }
            if let Some(seq) = seq {
                let expected = format!("javac-server:{seq}");
                if s.running.as_deref() != Some(expected.as_str()) {
                    return Ok(None);
                }
            }
            let args = std::mem::take(&mut s.javac_args);
            if args.is_empty() {
                if let Some(id) = s.running.clone() {
                    let done = openidea_plugin::RunExited {
                        id,
                        config: "javac".into(),
                        status: Some(1),
                        killed: false,
                    };
                    return process_exited(root, &done, matches);
                }
                return Ok(None);
            }
            host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 常驻增量 javac 不可用（{reason}），回退原后台 javac"));
            match host::start_run("javac", &args, false) {
                Ok(id) => {
                    s.running = Some(id);
                    s.compile_requested = false;
                    s.mark_tracked();
                    persist(root, &s)?;
                    let text = format!("常驻 javac 不可用（{reason}），已回退原后台 javac 编译");
                    status_window(root, &s, "常驻 javac 不可用，已回退原后台 javac 编译");
                    set_ui_message(root, "info", &text);
                    Ok(Some("已回退原后台 javac 编译".into()))
                }
                Err(_) => {
                    let Some(id) = s.running.clone() else { return Ok(None); };
                    let done = openidea_plugin::RunExited {
                        id,
                        config: "javac".into(),
                        status: Some(1),
                        killed: false,
                    };
                    process_exited(root, &done, matches)
                }
            }
        }
    }
}

fn handle_project_closed(raw: &str) -> Result<(), Error> {
    invalidate_reactor_cache(raw);
    fast::invalidate(raw);
    compiler::release_now(raw);
    if let Ok(mut s) = read(raw) {
        let had = s.has_transient() || s.reload_pending || s.dirty_at.is_some();
        s.pending_run = None;
        s.running = None;
        s.compile_requested = false;
        s.repair_modules.clear();
        s.repair_clean = false;
        s.package_running = None;
        s.package_seq = None;
        s.app_running = None;
        s.start_after_package = false;
    s.abi_before.clear();
    s.abi_candidates.clear();
    s.pending_resources.clear();
    s.inflight_pending.clear();
    s.inflight_resources.clear();
    s.inflight_active = false;
        s.last_agent_restart_at = None;
        s.reload_pending = false;
        s.deps_running = None;
        s.deps_key = None;
        s.deps_start_after = false;
        s.deps_main_class = None;
        s.javac_files.clear();
        s.javac_module = None;
        s.javac_args.clear();
        s.compile_baseline.clear();
        s.force_maven_compile = false;
        s.unverified_java = None;
        s.clear_dirty();
        s.tracked_by = None;
        if had { let _ = persist(raw, &s); }
    }
    reset_global_neutral();
    Ok(())
}

struct FileEventEntry {
    path: String,
    check_agent: bool,
    delay_ms: u64,
    reschedule_same: bool,
    files_changed: bool,
}

fn file_event_paths(event: &Event) -> Option<(Vec<&str>, bool, u64, bool, bool)> {
    match event {
        Event::DocumentChanged(d) => Some((vec![d.path.as_str()], false, DOCUMENT_IDLE_MS, false, false)),
        Event::FileSaved(path) => Some((vec![path.as_str()], true, SAVE_FAST_MS, true, false)),
        Event::FilesChanged(f) => {
            let mut seen: BTreeSet<String> = BTreeSet::new();
            let mut paths: Vec<&str> = Vec::new();
            for path in f.created.iter().chain(&f.modified).chain(&f.removed) {
                if seen.insert(path_key(path)) {
                    paths.push(path.as_str());
                }
            }
            // 原始列表可能混入无关路径、生成物与重复路径，不能在这里按数量决定批量档；
            // 先标记为单文件候选，按项目相关性过滤并核对真实内容变化后再计数。
            Some((paths, true, FILES_CHANGED_SINGLE_MS, false, true))
        }
        _ => None,
    }
}

fn is_agent_status_path(root: &str, path: &str) -> bool {
    let norm = path.replace('\\', "/");
    norm == ".echo-agent/status.json"
        || rel_from_abs(root, path).is_some_and(|rel| rel.eq_ignore_ascii_case(".echo-agent/status.json"))
}

fn is_pom_path(root: &str, path: &str) -> bool {
    let rel = rel_from_abs(root, path).unwrap_or_else(|| norm_rel(path));
    let rel = rel.replace('\\', "/").to_ascii_lowercase();
    rel == "pom.xml" || rel.ends_with("/pom.xml")
}

/// 防抖等待期间异步预启动常驻 javac；已存在会话时直接跳过，不重复解析/提取 Agent JAR。
fn prewarm_resident_compiler(p: &Project, root: &str) {
    if compiler::has_session(root) { return; }
    let java = crate::host_program(root);
    if java.trim().is_empty() { return; }
    let jar = match echo::agent_jar(root) {
        Ok(jar) => jar,
        Err(e) => {
            host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 预启动常驻 javac 跳过（{e}）"));
            return;
        }
    };
    let warmup_argfile = if p.exists(exploded::JAVAC_FILE).unwrap_or(false) {
        Some(join(&exploded::normalize_abs(root), exploded::JAVAC_FILE))
    } else {
        None
    };
    if let Err(e) = compiler::prewarm(p, root, &java, &jar, now(), warmup_argfile.as_deref()) {
        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 预启动常驻 javac 失败（{e}）"));
    }
}

/// 同一批事件按项目合并：配置/状态每项目只读写一次，先按配置与路径过滤无关文件，
/// 同一路径去重后最多读取一次源码；暂停状态不读取源码；Agent 状态文件仍按保存/文件变化处理。
fn process_file_events(
    entries: &[FileEventEntry],
    ctx_root: Option<&str>,
    ctx_project: Option<&Project>,
) -> Result<Vec<String>, Error> {
    struct BatchPath {
        path: String,
        check_agent: bool,
        delay_ms: u64,
        reschedule_same: bool,
        files_changed: bool,
    }
    struct Batch {
        root: String,
        paths: BTreeMap<String, BatchPath>,
    }
    let roots = candidate_roots(ctx_root);
    let mut batches: BTreeMap<String, Batch> = BTreeMap::new();
    let mut immediate_roots: Vec<String> = Vec::new();
    for entry in entries {
        let target = resolve_path_root(&entry.path, ctx_root, &roots)
            .or_else(|| ctx_root.map(str::to_owned));
        let Some(target) = target else { continue; };
        let batch = batches.entry(canonical_root(&target)).or_insert_with(|| Batch {
            root: target.clone(),
            paths: BTreeMap::new(),
        });
        batch.paths.entry(path_key(&entry.path))
            .and_modify(|existing| {
                existing.check_agent |= entry.check_agent;
                // 批量文件事件保持 1200ms；同批同时有保存与文档事件时按保存加速。
                existing.delay_ms = if existing.delay_ms == IDLE_MS || entry.delay_ms == IDLE_MS {
                    IDLE_MS
                } else {
                    existing.delay_ms.min(entry.delay_ms)
                };
                existing.reschedule_same |= entry.reschedule_same;
                existing.files_changed |= entry.files_changed;
            })
            .or_insert(BatchPath {
                path: entry.path.clone(),
                check_agent: entry.check_agent,
                delay_ms: entry.delay_ms,
                reschedule_same: entry.reschedule_same,
                files_changed: entry.files_changed,
            });
    }
    for batch in batches.into_values() {
        // 每批只查询一次常驻 javac 在途序号；后续 class 落盘匹配与结果读取共用该快照。
        let pending_seq = compiler::pending_seq(&batch.root);
        // POM 事件即使不属于源码/资源也要先让 reactor 缓存失效，再做无关文件过滤。
        if batch.paths.values().any(|item| is_pom_path(&batch.root, &item.path)) {
            invalidate_reactor_cache(&batch.root);
            fast::invalidate(&batch.root);
        }
        let Some(c) = load(&batch.root)? else { continue; };
        let matches = ctx_root.is_some_and(|r| same_root(r, &batch.root));
        let fallback = if matches { None } else { project_for_root(&batch.root) };
        let project = if matches { ctx_project } else { fallback.as_ref() };
        let mut relevant_paths: Vec<(String, u64, bool, bool)> = Vec::new();
        let mut status_paths: Vec<String> = Vec::new();
        let mut saw_class_output = false;
        for (_, item) in batch.paths {
            if relevant(&batch.root, &item.path, &c) {
                relevant_paths.push((item.path.clone(), item.delay_ms, item.reschedule_same, item.files_changed));
            }
            // 无在途请求或已确认本批有 class 落盘时不再遍历模块匹配 class 路径，避免批量输出拖慢宿主。
            if pending_seq.is_some() && !saw_class_output
                && item.check_agent && is_project_class_output(&batch.root, &item.path, &c)
            {
                saw_class_output = true;
            }
            if item.check_agent && is_agent_status_path(&batch.root, &item.path) {
                status_paths.push(item.path);
            }
        }
        let saw_agent_status = !status_paths.is_empty();
        if relevant_paths.is_empty() && status_paths.is_empty() && !saw_class_output { continue; }
        let mut s = read(&batch.root)?;
        let mut state_changed = false;
        if !c.enabled { s.pause(); state_changed = true; }
        let had_backlog_before = s.running.is_some() || s.compile_requested || s.inflight_active
            || s.force_maven_compile || s.dirty_at.is_some()
            || !s.pending.is_empty() || !s.pending_resources.is_empty()
            || !s.inflight_pending.is_empty() || !s.inflight_resources.is_empty();
        let mut immediate_ready = false;
        let mut java_changed = false;
        if s.enabled {
            if let Some(p) = project {
                let current = now();
                if relevant_paths.len() > MAX_SYNC_FINGERPRINT_READS {
                    // 超阈值不逐个读取源码指纹，全部合并进待编译集合并交由一次 Maven 增量编译处理。
                    let paths: Vec<String> = relevant_paths.iter().map(|(path, _, _, _)| path.clone()).collect();
                    java_changed = paths.iter().any(|path| path.replace('\\', "/").ends_with(".java"));
                    s.enqueue_bulk_paths(&paths, current);
                    state_changed = true;
                } else {
                    // 先核对真实内容变化：FilesChanged 中的无关文件已过滤，重复路径已去重，
                    // 无内容变化的 FilesChanged 回声不再计数、入队或重置防抖。
                    let mut prepared: Vec<(String, String, Option<u64>, u64, bool, bool, bool)> = Vec::new();
                    for (path, delay_ms, reschedule_same, files_changed) in relevant_paths {
                        let key = path_key(&path);
                        let hash = fingerprint(p, &path)?;
                        let changed = s.fingerprints.get(&key) != Some(&hash);
                        if files_changed && !changed && !reschedule_same {
                            continue;
                        }
                        prepared.push((key, path, hash, delay_ms, reschedule_same, files_changed, changed));
                    }
                    let changed_keys: BTreeSet<String> = prepared.iter()
                        .filter(|(_, _, _, _, _, _, changed)| *changed)
                        .map(|(key, _, _, _, _, _, _)| key.clone())
                        .collect();
                    let has_files_changed = prepared.iter().any(|(_, _, _, _, _, files_changed, _)| *files_changed);
                    // 只有真实存在多个相关且内容变化的唯一文件时才走 1200ms 批量合并；
                    // 单文件（含同批无关/重复/同内容路径）走 100-200ms 加速档。
                    let multi_files_changed = has_files_changed && changed_keys.len() > 1;
                    let single_persisted_changed = !multi_files_changed && changed_keys.len() == 1
                        && prepared.iter().any(|(_, _, hash, delay_ms, _, files_changed, changed)| {
                            *changed && hash.is_some()
                                && (*files_changed || *delay_ms == SAVE_FAST_MS)
                        });
                    for (key, path, hash, delay_ms, reschedule_same, _files_changed, _changed) in prepared {
                        if _changed && path.replace('\\', "/").ends_with(".java") { java_changed = true; }
                        let delay_ms = if multi_files_changed { IDLE_MS } else { delay_ms };
                        s.record_change(key, path, hash, current, delay_ms, reschedule_same);
                        state_changed = true;
                    }
                    if !had_backlog_before && single_persisted_changed && s.single_file_fast_allowed(current) {
                        immediate_ready = true;
                    }
                }
            }
        }
        let prewarm_ready = project.is_some() && s.enabled && java_changed && s.dirty_at.is_some()
            && s.app_running.is_some() && s.running.is_none() && !s.compile_requested
            && !s.inflight_active && !s.force_maven_compile && !immediate_ready;
        let in_flight_javac = s.running.as_deref()
            .and_then(|id| id.strip_prefix("javac-server:"))
            .and_then(|seq| seq.parse::<u64>().ok())
            .zip(pending_seq)
            .is_some_and(|(running_seq, pending_seq)| running_seq == pending_seq);
        // 纯 class 落盘在请求处理前若未改动状态则跳过无变化写盘，后续结果处理仍照常执行。
        if state_changed { persist(&batch.root, &s)?; }
        if immediate_ready {
            immediate_roots.push(batch.root.clone());
        }
        if let Some(p) = project {
            for path in &status_paths {
                if let Err(e) = handle_agent_status(p, &batch.root, &c, path) {
                    host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 处理 Agent 状态文件失败：{e}"));
                }
            }
        }
        if prewarm_ready {
            if let Some(p) = project {
                prewarm_resident_compiler(p, &batch.root);
            }
        }
        if in_flight_javac && (saw_class_output || saw_agent_status) {
            // 每批末最多一次额外非阻塞读取；未完成时不改已有轮询定时器，完成/不可用仍走原校验与回退。
            let outcome = compiler::poll_early(&batch.root, now());
            if !matches!(outcome, compiler::PollOutcome::Pending | compiler::PollOutcome::Idle) {
                if let Err(e) = process_compiler_outcome(&batch.root, outcome, ctx_root) {
                    host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 提前读取常驻 javac 结果失败：{e}"));
                }
            }
        }
    }
    Ok(immediate_roots)
}

fn auto_compile_from_events(
    root: &str,
    p: &Project,
    immediate: bool,
    status_detail: Option<&str>,
) -> Result<(), Error> {
    let Some(c) = load(root)? else {
        clear_window_status();
        return Ok(());
    };
    let mut s = read(root)?;
    if !c.enabled { s.pause(); persist(root, &s)?; }
    let default_detail = if s.running.is_some() || s.compile_requested {
        "正在编译；期间修改会在本次完成后补编译一次"
    } else if s.enabled && s.dirty_at.is_some() {
        "等待停止修改后保存并编译所选模块（文档约0.8秒、保存/单文件约0.25秒、多文件批量约1.2秒）"
    } else {
        "只监控所选模块的源码与资源，忽略编译输出与 rebel.xml"
    };
    status_window(root, &s, status_detail.unwrap_or(default_detail));
    let outcome = if immediate {
        maybe_auto_compile_with(p, root, &c, &mut s, true)
    } else {
        maybe_auto_compile(p, root, &c, &mut s)
    };
    if let Err(e) = outcome {
        // A failed launch/save is one failure, never an automatic retry loop.
        s.clear_dirty();
        s.compile_requested = false;
        s.compile_started_at = None;
        s.last_compile_ok = Some(false);
        s.last_compile_ms = None;
        s.tracked_by = if s.has_transient() { Some(current_instance()) } else { None };
        persist(root, &s)?;
        status_window(root, &s, &format!("上次启动编译失败：{e}"));
        set_ui_message(root, "error", &format!("上次启动编译失败：{e}"));
        return Err(e);
    }
    Ok(())
}

pub(super) fn events(events: &[Event], ctx: &Invocation) {
    let result = (|| -> Result<(), Error> {
        let ctx_project = ctx.project();
        let ctx_root = ctx_project.as_ref().and_then(|p| p.root().ok());
        let mut status_detail: Option<String> = None;
        let mut pending_file_events: Vec<FileEventEntry> = Vec::new();
        let mut immediate_roots: Vec<String> = Vec::new();

        for event in events {
            if let Some((paths, check_agent, delay_ms, reschedule_same, files_changed)) = file_event_paths(event) {
                for path in paths {
                    pending_file_events.push(FileEventEntry {
                        path: path.to_owned(),
                        check_agent,
                        delay_ms,
                        reschedule_same,
                        files_changed,
                    });
                }
                continue;
            }
            if !pending_file_events.is_empty() {
                let batch = std::mem::take(&mut pending_file_events);
                immediate_roots.extend(process_file_events(&batch, ctx_root.as_deref(), ctx_project.as_ref())?);
                if let (Some(root), Some(p)) = (ctx_root.as_deref(), ctx_project.as_ref()) {
                    if immediate_roots.iter().any(|r| same_root(r, root)) {
                        immediate_roots.retain(|r| !same_root(r, root));
                        auto_compile_from_events(root, p, true, None)?;
                    }
                }
            }
            if let Event::ProjectClosed(root) = event {
                handle_project_closed(root)?;
                continue;
            }
            if let Event::Timer(id) = event {
                let roots = candidate_roots(ctx_root.as_deref());
                if let Some(detail) = handle_timer(id, ctx, ctx_root.as_deref(), &roots)? {
                    status_detail = Some(detail);
                }
                continue;
            }
            if let Some(started) = event.run_started() {
                let roots = candidate_roots(ctx_root.as_deref());
                if let Some(target) = resolve_started(&roots, ctx_root.as_deref(), &started) {
                    let matches = ctx_root.as_deref().is_some_and(|r| same_root(r, &target));
                    if let Some(detail) = process_started(&target, &started)? {
                        if matches { status_detail = Some(detail); }
                    }
                } else {
                    host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 无法归属的运行启动事件 {}", started.id));
                }
                continue;
            }
            if let Some(done) = event.run_exited() {
                let roots = candidate_roots(ctx_root.as_deref());
                if let Some(target) = resolve_exited(&roots, ctx_root.as_deref(), &done) {
                    let matches = ctx_root.as_deref().is_some_and(|r| same_root(r, &target));
                    if let Some(detail) = process_exited(&target, &done, matches)? {
                        if matches { status_detail = Some(detail); }
                    }
                } else {
                    host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 无法归属的运行退出事件 {}", done.id));
                }
                continue;
            }
        }
        if !pending_file_events.is_empty() {
            let batch = std::mem::take(&mut pending_file_events);
            immediate_roots.extend(process_file_events(&batch, ctx_root.as_deref(), ctx_project.as_ref())?);
        }

        if let Some(root) = ctx_root {
            let Some(p) = ctx_project.as_ref() else { return Ok(()); };
            let immediate = immediate_roots.iter().any(|r| same_root(r, &root));
            auto_compile_from_events(&root, p, immediate, status_detail.as_deref())?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        if let Some(p) = ctx.project() {
            let _ = host::notify_with_actions(
                NotificationLevel::Error,
                "自动编译失败",
                &e.to_string(),
                &[NotificationAction::new("重新编译", "compile")],
            );
            let _ = p;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    /// 宿主实际剩余毫秒必须落在 max(250, 目标防抖 - 从 dirty_at 至今已过毫秒)..=目标防抖。
    fn assert_host_debounce_delay(mock: &MockHost, root: &str, dirty_at: u64, target_ms: u64) {
        let delay = mock.timers().get(&debounce_timer_id(root)).copied().unwrap() as u64;
        let elapsed = now().saturating_sub(dirty_at);
        let min = target_ms.saturating_sub(elapsed).max(250);
        assert!((min..=target_ms).contains(&delay), "宿主剩余 {delay}ms 应在 {min}..={target_ms}ms");
    }

    #[test]
    fn debounce_resets_on_changes_but_not_save_echoes() {
        let mut s = State { enabled: true, ..Default::default() };
        s.changed("a".into(), Some(1), 0);
        assert!(!s.due(1_199));
        assert!(s.due(1_200));
        s.changed("a".into(), Some(2), 1_000);
        assert!(!s.due(2_199));
        // 同内容保存回声（哈希不变）不能重置末次防抖时间。
        s.changed("a".into(), Some(2), 2_100);
        assert_eq!(s.dirty_at, Some(1_000));
        assert!(s.due(2_200));
    }

    #[test]
    fn repeated_same_content_save_only_advances_deadline_and_keeps_scheduled_timer() {
        let mock = MockHost::install();
        let mut s = State { enabled: true, ..Default::default() };
        let key = path_key("/p/A.java");
        s.record_change(key.clone(), "/p/A.java".into(), Some(1), 1_000, DOCUMENT_IDLE_MS, false);
        s.record_change(key.clone(), "/p/A.java".into(), Some(1), 1_100, SAVE_FAST_MS, true);
        assert_eq!(s.dirty_at, Some(1_100));
        assert_eq!(s.dirty_delay_ms, Some(SAVE_FAST_MS));
        assert_eq!(s.dirty_at.unwrap() + SAVE_FAST_MS, 1_200, "截止时间提前到保存加速档");
        let deadline = s.dirty_at.unwrap() + SAVE_FAST_MS;

        // 同一逻辑截止时间已排定定时器时，后到的同内容保存不得改动状态或重置定时器。
        s.dirty_at = Some(1_000);
        s.dirty_delay_ms = Some(SAVE_FAST_MS);
        s.timer_deadline = None;
        s.timer_due_at = None;
        schedule_auto_compile("/project", &mut s, 1_000).unwrap();
        let due = s.timer_due_at;
        s.record_change(key.clone(), "/p/A.java".into(), Some(1), 1_200, SAVE_FAST_MS, true);
        assert_eq!(s.dirty_at, Some(1_000), "更晚的同内容保存不得延后截止时间");
        assert_eq!(s.dirty_delay_ms, Some(SAVE_FAST_MS));
        schedule_auto_compile("/project", &mut s, 1_200).unwrap();
        assert_eq!(s.timer_due_at, due, "不得重置已排定的保存定时器");
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));

        // 新内容重新排定更晚的截止时间时仍正常重排定时器。
        s.record_change(key, "/p/A.java".into(), Some(2), 1_300, DOCUMENT_IDLE_MS, false);
        assert_eq!(s.dirty_delay_ms, Some(DOCUMENT_IDLE_MS));
        assert!(s.dirty_at.unwrap() + DOCUMENT_IDLE_MS > deadline);
        schedule_auto_compile("/project", &mut s, 1_300).unwrap();
        assert!(s.timer_due_at > due, "新内容应重排更晚的定时器");
    }

    #[test]
    fn edits_during_build_merge_into_one_follow_up() {
        let mut s = State { enabled: true, ..Default::default() };
        s.started("first".into());
        s.changed("a".into(), Some(1), 100);
        s.changed("b".into(), Some(2), 200);
        assert!(!s.due(10_000));
        assert!(!s.finished("app"));
        assert!(s.finished("first"));
        assert!(s.due(10_000));
        s.started("second".into());
        assert!(s.finished("second"));
        assert!(!s.due(20_000));
    }

    #[test]
    fn pause_clears_pending_work_but_does_not_kill_running_build() {
        let mut s = State { enabled: true, dirty_at: Some(0), running: Some("build".into()), ..Default::default() };
        s.pause();
        assert_eq!(s.running.as_deref(), Some("build"));
        assert!(s.finished("build"));
        assert!(!s.due(10_000));
    }

    #[test]
    fn state_survives_reclamation_and_projects_are_isolated() {
        let _mock = MockHost::install();
        let s = State { enabled: true, dirty_at: Some(10), running: Some("run-1".into()), ..Default::default() };
        persist("D:/project", &s).unwrap();
        assert_eq!(read("D:\\project").unwrap().running.as_deref(), Some("run-1"));
        assert!(read("D:/other").unwrap().enabled);
    }

    #[test]
fn selected_modules_exclude_siblings_and_generated_files() {
        let c = crate::tests::config();
        assert!(relevant("/project", "/project/app/src/main/java/Test.java", &c));
        assert!(relevant("/project", "/project/app/src/main/resources/mapper/X.xml", &c));
        for p in ["/project/other/src/main/java/Test.java", "/project/app2/src/main/java/Test.java", "/project/app/target/classes/Test.class", "/project/app/src/main/resources/rebel.xml", "/project/app/src/main/resources/rebel.xml.jrebel-backup-1"] {
            assert!(!relevant("/project", p, &c), "{p}");
        }
    }

    #[test]
    fn failed_save_prevents_launch_and_manual_clicks_do_not_overlap() {
        let mock = MockHost::install();
        let p = mock.invocation().project().unwrap();
        let c = crate::tests::config();
        mock.on_command("file.save", |_| Err("save rejected".into()));
        assert!(manual(&p, &c).is_err());
        assert!(mock.configuration_runs().is_empty());
        assert!(read("/project").unwrap().running.is_none());
        persist("/project", &State { running: Some("existing".into()), ..Default::default() }).unwrap();
        assert!(manual(&p, &c).unwrap().unwrap().contains("正在进行中"));
        assert!(mock.configuration_runs().is_empty());
    }

    #[test]
    fn manual_compile_double_click_blocks_concurrency_and_failure_allows_retry() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        let p = mock.invocation().project().unwrap();

        let first = manual(&p, &c).unwrap().unwrap();
        assert!(first.contains("已受理") || first.contains("正在编译"), "{first}");
        assert_eq!(mock.configuration_runs().len(), 1);
        let s = read("/project").unwrap();
        assert!(s.running.is_some());
        assert!(!s.compile_requested);
        assert!(mock.status_items()["auto"].text.contains("编译中"));
        assert!(mock.status_items()["auto"].text.contains("自动开"));

        let second = manual(&p, &c).unwrap().unwrap();
        assert!(second.contains("正在进行中"), "{second}");
        assert_eq!(mock.configuration_runs().len(), 1, "快速双击不能并发启动第二次编译");
        assert!(read("/project").unwrap().dirty_at.is_none(), "双击不应排入额外后续编译");

        let build_id = "mock-run-0";
        let failed = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":build_id,"config":"compile","status":1,"killed":false}).to_string() };
        events(&[failed], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none());
        assert_eq!(s.last_compile_ok, Some(false));
        let text = mock.status_items()["auto"].text.clone();
        assert!(!text.contains("编译中") && text.contains("自动开"), "失败后状态栏应回落到开关状态: {text}");
        assert!(mock.notifications().iter().any(|n| n.level == NotificationLevel::Error && n.body.contains("编译失败")));

        let retry = manual(&p, &c).unwrap().unwrap();
        assert!(retry.contains("已受理") || retry.contains("正在编译"), "{retry}");
        assert_eq!(mock.configuration_runs().len(), 2, "失败后必须可重试");
        let ok = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"mock-run-1","config":"compile","status":0,"killed":false}).to_string() };
        events(&[ok], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none());
        assert_eq!(s.last_compile_ok, Some(true));
        assert!(!mock.status_items()["auto"].text.contains("编译中"));
    }

    #[test]
    fn failed_build_reports_error_and_runs_only_one_queued_build() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        let saves = std::rc::Rc::new(std::cell::Cell::new(0));
        let saved = saves.clone();
        mock.on_command("file.save", move |_| { saved.set(saved.get() + 1); Ok(None) });
        persist("/project", &State { enabled: true, running: Some("old".into()), dirty_at: Some(now().saturating_sub(5_001)), ..Default::default() }).unwrap();
        let event = Event::Other { kind: "run-exited".into(), data: r#"{"id":"old","config":"compile","status":1,"killed":false}"#.into() };
        events(&[event.clone()], &mock.invocation());
        assert_eq!(mock.configuration_runs().len(), 1);
        assert_eq!(saves.get(), 1);
        assert!(mock.notifications().iter().any(|n| n.level == NotificationLevel::Error && n.body.contains("编译失败")));
        events(&[event], &mock.invocation());
        assert_eq!(mock.configuration_runs().len(), 1, "duplicate completion must not start another build");
        assert!(read("/project").unwrap().dirty_at.is_none());
    }

    #[test]
    fn enabled_state_seeds_existing_buffers_without_saving_or_building() {
        let mock = MockHost::install();
        persist("/project", &State { enabled: false, manual_override: Some(false), ..Default::default() }).unwrap();
        mock.open_editor("/project/app/src/main/java/Test.java", "java", "unsaved existing work", &[]);
        let p = mock.invocation().project().unwrap();
        toggle(&p, &crate::tests::config()).unwrap();
        let s = read("/project").unwrap();
        assert!(s.enabled);
        assert!(s.dirty_at.is_none());
        assert!(mock.configuration_runs().is_empty());
    }

    #[test]
    fn auto_compile_uses_trailing_1200ms_timer_and_saves_before_one_build() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 1; }");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        let _p = mock.invocation().project().unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        let saved = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = saved.clone();
        mock.on_command("file.save", move |_| { flag.set(true); Ok(None) });
        let started = std::time::Instant::now();
        let event = Event::FileSaved("/project/app/src/main/java/demo/App.java".into());
        events(&[event.clone()], &mock.invocation());
        assert!(started.elapsed() < std::time::Duration::from_millis(500), "事件回调不应阻塞等待防抖");
        assert!(!saved.get());
        let s = read("/project").unwrap();
        assert!(s.dirty_at.is_some());
        assert!(s.pending.iter().any(|p| p.ends_with("App.java")));
        let delay = mock.timers().get(&debounce_timer_id("/project")).copied().unwrap();
        assert_eq!(delay, 250, "保存加速受宿主定时器 250ms 下限约束");
        // 同内容保存回声已入队时提前截止时间但不新增 pending；新内容才重新入队。
        let dirty_at = s.dirty_at;
        std::thread::sleep(std::time::Duration::from_millis(5));
        events(&[event], &mock.invocation());
        let same = read("/project").unwrap();
        assert_eq!(same.dirty_at, dirty_at, "同内容保存不得推迟截止时间");
        assert_eq!(same.timer_due_at, s.timer_due_at, "不得重复重置已排定保存定时器");
        assert_eq!(same.pending.len(), 1);
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));
        assert_eq!(mock.configuration_runs().len(), 0, "防抖未到不能启动编译");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 2; }");
        events(&[Event::FileSaved("/project/app/src/main/java/demo/App.java".into())], &mock.invocation());
        let changed = read("/project").unwrap();
        assert!(changed.dirty_at >= dirty_at);
        assert_eq!(changed.pending.len(), 1);
        let delay = mock.timers().get(&debounce_timer_id("/project")).copied().unwrap();
        assert_eq!(delay, 250);
        // 模拟宿主触发防抖定时器并启动一次编译。
        let mut due_state = read("/project").unwrap();
        due_state.dirty_at = Some(now().saturating_sub(SAVE_FAST_MS + 1));
        persist("/project", &due_state).unwrap();
        let timer = mock.fire_timer(&debounce_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        assert_eq!(mock.configuration_runs().len(), 1);
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && s.dirty_at.is_none());
        assert!(saved.get());
        assert!(s.last_change_to_compile_ms.is_some());
    }

    #[test]
    fn consecutive_same_file_persisted_save_starts_immediately_without_host_debounce_wait() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let source = "/project/app/src/main/java/demo/App.java";
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 1; }");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        let p = mock.invocation().project().unwrap();
        let old_hash = fingerprint(&p, source).unwrap();
        let started_at = now().saturating_sub(SAME_FILE_FAST_MIN_GAP_MS + 50);
        persist("/project", &State {
            enabled: true,
            fingerprints: BTreeMap::from([(path_key(source), old_hash)]),
            last_single_file: Some(path_key(source)),
            last_compile_started_at: Some(started_at),
            last_compile_ok: Some(true),
            ..Default::default()
        }).unwrap();
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 2; }");
        events(&[Event::FileSaved(source.into())], &mock.invocation());
        assert_eq!(mock.configuration_runs().len(), 1, "同一已成功单文件的新内容保存应立即触发编译");
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && s.dirty_at.is_none());
        assert!(!mock.timers().contains_key(&debounce_timer_id("/project")), "立即触发应绕开宿主 250ms 防抖等待");
    }

    #[test]
    fn same_file_fast_path_keeps_normal_merge_for_first_other_document_missing_batch_and_busy() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let a = "/project/app/src/main/java/demo/A.java";
        let b = "/project/app/src/main/java/demo/B.java";
        mock.add_file("app/src/main/java/demo/A.java", "package demo; class A { int v = 1; }");
        mock.add_file("app/src/main/java/demo/B.java", "package demo; class B { int v = 1; }");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        let started_at = now().saturating_sub(SAME_FILE_FAST_MIN_GAP_MS + 50);
        let base = |last: Option<&str>| State {
            enabled: true,
            last_single_file: last.map(path_key),
            last_compile_started_at: Some(started_at),
            last_compile_ok: Some(true),
            ..Default::default()
        };
        // 首次：没有上次成功单文件记录。
        persist("/project", &base(None)).unwrap();
        events(&[Event::FileSaved(a.into())], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && s.dirty_at.is_some());
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));
        // 不同文件：上次成功处理的是 B，本次保存 A。
        persist("/project", &base(Some(b))).unwrap();
        events(&[Event::FileSaved(a.into())], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && s.dirty_at.is_some());
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));
        // 文档输入：不是已落盘 FileSaved/FilesChanged。
        mock.add_file("app/src/main/java/demo/A.java", "package demo; class A { int v = 2; }");
        persist("/project", &base(Some(a))).unwrap();
        events(&[Event::DocumentChanged(openidea_plugin::DocumentChanged { path: a.into(), ..Default::default() })], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && s.dirty_at.is_some());
        assert_eq!(s.dirty_delay_ms, Some(DOCUMENT_IDLE_MS));
        assert_host_debounce_delay(&mock, "/project", s.dirty_at.unwrap(), DOCUMENT_IDLE_MS);
        // 缺失文件：指纹为 None，不得走立即路径。
        let missing = "/project/app/src/main/java/demo/Missing.java";
        let mut missing_state = base(Some(missing));
        missing_state.fingerprints.insert(path_key(missing), Some(123));
        persist("/project", &missing_state).unwrap();
        events(&[Event::FileSaved(missing.into())], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && s.dirty_at.is_some());
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));
        // 真实批量：两个相关文件同时真实变化。
        mock.add_file("app/src/main/java/demo/B.java", "package demo; class B { int v = 2; }");
        persist("/project", &base(Some(a))).unwrap();
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            modified: vec![a.into(), b.into()],
            ..Default::default()
        })], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && s.dirty_delay_ms == Some(IDLE_MS) && s.pending.len() == 2);
        assert_host_debounce_delay(&mock, "/project", s.dirty_at.unwrap(), IDLE_MS);
        // 忙时：已有在途编译，保存只能合并等待。
        mock.add_file("app/src/main/java/demo/A.java", "package demo; class A { int v = 3; }");
        let mut busy = base(Some(a));
        busy.running = Some("old-compile".into());
        persist("/project", &busy).unwrap();
        events(&[Event::FileSaved(a.into())], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.running.as_deref(), Some("old-compile"));
        assert!(s.dirty_at.is_some() && s.pending.iter().any(|p| p.ends_with("A.java")));
        assert!(mock.configuration_runs().is_empty(), "上述合并场景均不得立即启动编译");
        // 上次失败：即使仍残留旧单文件成功记录，也不得复用旧成功立即触发。
        mock.add_file("app/src/main/java/demo/A.java", "package demo; class A { int v = 4; }");
        let mut failed = base(Some(a));
        failed.last_compile_ok = Some(false);
        persist("/project", &failed).unwrap();
        events(&[Event::FileSaved(a.into())], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && s.dirty_at.is_some());
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));
        assert!(mock.configuration_runs().is_empty(), "上次失败后不得误用旧成功立即触发");
    }

    #[test]
    fn debug_compile_requests_host_reload_only_after_timer() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let arg = std::rc::Rc::new(std::cell::RefCell::new(None::<Option<String>>));
        let (calls2, arg2) = (calls.clone(), arg.clone());
        mock.on_command("debug.reloadChangedClasses", move |a| {
            calls2.set(calls2.get() + 1);
            *arg2.borrow_mut() = Some(a.map(str::to_owned));
            Ok(None)
        });
        persist("/project", &State { enabled: true, running: Some("build".into()), ..Default::default() }).unwrap();
        let event = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"build","config":"compile","status":0,"killed":false}).to_string() };
        events(&[event], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.reload_pending);
        assert!(mock.timers().contains_key(&reload_timer_id("/project")));
        assert_eq!(calls.get(), 0, "重定义不能在 run-exited 回调里同步重入宿主");
        let timer = mock.fire_timer(&reload_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        assert_eq!(calls.get(), 1);
        assert_eq!(*arg.borrow(), Some(None));
        assert!(!read("/project").unwrap().reload_pending);
    }

    #[test]
    fn host_reload_command_rejection_keeps_service_clears_handoff_and_allows_retry() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        debug_project_with_app(&mock);
        let app_id = host::start_run("app", &[], false).unwrap();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let reject = std::rc::Rc::new(std::cell::Cell::new(true));
        let (calls2, reject2) = (calls.clone(), reject.clone());
        mock.on_command("debug.reloadChangedClasses", move |_| {
            calls2.set(calls2.get() + 1);
            if reject2.get() { Err("command rejected".into()) } else { Ok(None) }
        });
        persist(
            "/project",
            &State {
                enabled: true,
                running: Some("build".into()),
                app_running: Some(app_id.clone()),
                change_seq: 1,
                ..Default::default()
            },
        )
        .unwrap();
        events(&[compile_ok_event("build")], &mock.invocation());
        assert!(read("/project").unwrap().reload_pending);
        assert_eq!(mock.configuration_runs().len(), 1);
        let timer = mock.fire_timer(&reload_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        assert_eq!(calls.get(), 1);
        let s = read("/project").unwrap();
        assert!(!s.reload_pending, "失败后本次交接已结束");
        assert!(s.last_handoff_at.is_none(), "命令未提交成功不得保留交接时间");
        assert_eq!(s.app_running.as_deref(), Some(app_id.as_str()), "失败不得停止或替换运行服务");
        assert!(s.enabled, "失败不得关闭自动热更新");
        assert!(mock.stopped_runs().is_empty(), "失败不得停止服务");
        assert_eq!(mock.configuration_runs().len(), 1, "失败不得新建 run");
        assert!(
            mock.notifications().iter().any(|n| n.title == "宿主热重定义未触发" && n.body.contains("command rejected") && n.body.contains("服务未停止")),
            "{:?}",
            mock.notifications()
        );
        assert!(ui_message_banner("/project").contains("command rejected"));
        let item = mock.status_items()["auto"].clone();
        let tooltip = item.tooltip.unwrap_or_default();
        assert!(tooltip.contains("command rejected") && !tooltip.contains("已请求宿主重定义类") && !tooltip.contains("只监控所选模块"), "{tooltip}");
        record_redefined_event("/project");
        assert!(read("/project").unwrap().last_handoff_to_redefined_ms.is_none(), "失败后迟到的重定义事件不得误算耗时");

        reject.set(false);
        let mut retry_state = read("/project").unwrap();
        retry_state.running = Some("build-retry".into());
        persist("/project", &retry_state).unwrap();
        events(&[compile_ok_event("build-retry")], &mock.invocation());
        let timer = mock.fire_timer(&reload_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        assert_eq!(calls.get(), 2, "失败后重新编译必须可重试");
        let s = read("/project").unwrap();
        assert!(!s.reload_pending);
        assert!(s.last_handoff_at.is_some());
        assert_eq!(s.app_running.as_deref(), Some(app_id.as_str()));
        assert!(mock.stopped_runs().is_empty());
        assert_eq!(mock.configuration_runs().len(), 1);
        let tooltip = mock.status_items()["auto"].tooltip.clone().unwrap_or_default();
        assert!(tooltip.contains("已请求宿主重定义类"), "{tooltip}");
    }

    #[test]
    fn non_debug_or_failed_compile_never_requests_host_reload() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let calls2 = calls.clone();
        mock.on_command("debug.reloadChangedClasses", move |_| { calls2.set(calls2.get() + 1); Ok(None) });
        persist("/project", &State { enabled: true, running: Some("build".into()), ..Default::default() }).unwrap();
        let ok = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"build","config":"compile","status":0,"killed":false}).to_string() };
        events(&[ok], &mock.invocation());
        assert!(mock.timers().is_empty());
        assert_eq!(calls.get(), 0);
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        persist("/project", &State { enabled: true, running: Some("bad".into()), ..Default::default() }).unwrap();
        let bad = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"bad","config":"compile","status":1,"killed":false}).to_string() };
        events(&[bad], &mock.invocation());
        assert!(mock.timers().is_empty());
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn debug_compile_marks_jar_stale_and_repackages_when_app_stopped() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
        ]);
        mock.on_command("file.save", |_| Ok(None));
        persist("/project", &State { enabled: true, running: Some("build".into()), ..Default::default() }).unwrap();
        let event = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"build","config":"compile","status":0,"killed":false}).to_string() };
        events(&[event], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.jar_stale);
        assert_eq!(s.compile_seq, 1);
        assert_eq!(s.package_seq, Some(1));
        assert_eq!(s.package_running.as_deref(), Some("mock-run-0"));
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package"]);
        let id = s.package_running.unwrap();
        mock.add_file("app/target/app.jar", "jar");
        let done = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":id,"config":"package","status":0,"killed":false}).to_string() };
        events(&[done], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(!s.jar_stale);
        assert!(s.package_running.is_none());
    }

    #[test]
    fn running_app_defers_jar_repack_until_exit() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
        ]);
        mock.on_command("file.save", |_| Ok(None));
        persist("/project", &State { enabled: true, running: Some("build".into()), app_running: Some("app-1".into()), ..Default::default() }).unwrap();
        let event = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"build","config":"compile","status":0,"killed":false}).to_string() };
        events(&[event], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.jar_stale);
        assert!(s.package_running.is_none());
        assert!(mock.configuration_runs().is_empty(), "运行中不覆盖 jar");
        let exit = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"app-1","config":"app","status":0,"killed":false}).to_string() };
        events(&[exit], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.app_running.is_none());
        assert!(s.package_running.is_some());
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package"]);
    }

    #[test]
    fn prepare_debug_launch_repackages_then_autostarts_app() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        set_debug_run_configurations(&mock, vec![
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        let p = mock.invocation().project().unwrap();
        let msg = prepare_debug_launch(&p, "/project", &c).unwrap();
        assert!(msg.is_some());
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package"]);
        assert_eq!(mock.context_keys().get("run-state"), Some(&openidea_plugin::ContextValue::Text("preparing".into())));
        let s = read("/project").unwrap();
        assert!(s.start_after_package);
        let id = s.package_running.unwrap();
        mock.add_file("app/target/app.jar", "jar");
        let done = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":id,"config":"package","status":0,"killed":false}).to_string() };
        events(&[done], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package", "app"]);
        assert!(!runs[0].3, "package 辅助命令不调试");
        assert!(runs[1].3, "package 后的 app 入口必须请求 Java 调试器");
        assert!(!read("/project").unwrap().start_after_package);
    }

    #[test]
    fn manual_run_during_background_package_starts_app_after_success() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        set_debug_run_configurations(&mock, vec![
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        persist("/project", &State { enabled: true, jar_stale: true, package_running: Some("pkg".into()), package_seq: Some(0), ..Default::default() }).unwrap();
        let p = mock.invocation().project().unwrap();
        let msg = prepare_debug_launch(&p, "/project", &c).unwrap();
        assert!(msg.is_some());
        assert!(read("/project").unwrap().start_after_package);
        assert!(mock.configuration_runs().is_empty());
        mock.add_file("app/target/app.jar", "jar");
        let done = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"pkg","config":"package","status":0,"killed":false}).to_string() };
        events(&[done], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["app"]);
        assert!(runs[0].3, "package 后的 app 入口必须请求 Java 调试器");
        let s = read("/project").unwrap();
        assert!(!s.start_after_package);
        assert!(!s.jar_stale);
    }

    #[test]
    fn package_failure_keeps_stale_flag_and_does_not_autostart() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        persist("/project", &State { enabled: true, jar_stale: true, package_running: Some("pkg".into()), package_seq: Some(0), start_after_package: true, ..Default::default() }).unwrap();
        let done = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":"pkg","config":"package","status":1,"killed":false}).to_string() };
        events(&[done], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.jar_stale);
        assert!(s.package_running.is_none());
        assert!(!s.start_after_package);
        assert!(mock.configuration_runs().is_empty());
    }

    #[test]
    fn debug_java_launch_packages_missing_jar_verifies_target_and_retries() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java"]);
        mock.add_project("/project");
        mock.add_file("ruoyi-admin/pom.xml", "<project><parent><artifactId>oaV2-server</artifactId></parent><artifactId>oaV2-server-admin</artifactId></project>");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "ruoyi-admin/pom.xml".into();
        c.profile_mode = Some("manual".into());
        c.profile = "dev".into();
        c.java_args = vec!["-jar".into(), "ruoyi-admin/target/oaV2-server-admin.jar".into()];
        c.jvm_args.clear();
        c.compile_args = vec!["-T".into(), "1C".into(), "-pl".into(), "ruoyi-admin".into(), "-am".into(), "-Pdev".into(), "-DskipTests".into(), "compile".into()];
        save("/project", &c).unwrap();
        let agent = vec!["-javaagent:C:/Echo/echo-agent.jar".to_owned()];
        let entries = configs("/project", &c, &agent).unwrap();
        let app = entries.iter().find(|e| e.id == "app").unwrap();
        assert_eq!(app.cwd.as_deref(), Some("/project"));
        assert!(app.args.contains(&"-Dspring.profiles.active=dev".to_owned()), "{:?}", app.args);
        assert_eq!(app.args.iter().rev().nth(1).map(String::as_str), Some("-jar"));
        assert_eq!(app.args.last().map(String::as_str), Some("ruoyi-admin/target/oaV2-server-admin.jar"));
        let pkg = entries.iter().find(|e| e.id == "package").unwrap();
        assert_eq!(pkg.args, vec!["-pl", "ruoyi-admin", "-am", "-Pdev", "-DskipTests", "-Dmaven.test.skip=true", "package"]);
        set_debug_run_configurations(&mock, vec![
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        let p = mock.invocation().project().unwrap();

        let msg = prepare_debug_launch(&p, "/project", &c).unwrap().expect("缺 jar 应先打包");
        assert!(msg.contains("自动重打") && msg.contains("自动启动"), "{msg}");
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package"]);
        let s = read("/project").unwrap();
        assert!(s.start_after_package);
        let first_id = s.package_running.unwrap();

        // 打包退出 0 但真实目标仍未生成：不能启动，提示项目根解析后的准确路径并保留重试能力。
        let missing = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":first_id,"config":"package","status":0,"killed":false}).to_string() };
        events(&[missing], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.package_running.is_none() && !s.start_after_package && s.jar_stale);
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package"]);
        let banner = ui_message_banner("/project");
        assert!(banner.contains("/project/ruoyi-admin/target/oaV2-server-admin.jar"), "{banner}");
        assert!(banner.contains("不存在") && banner.contains("重新运行"), "{banner}");
        assert!(mock.notifications_with_actions().iter().any(|n| n.notification.level == NotificationLevel::Error
            && n.actions.iter().any(|a| a.command == "run")), "打包失败必须带可重试入口");

        // 重试：再次只启动一次 package，成功后核实真实目标存在才启动 app，且只启动一次。
        prepare_debug_launch(&p, "/project", &c).unwrap().expect("失败后重试仍应先打包");
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package", "package"]);
        let second_id = read("/project").unwrap().package_running.unwrap();
        mock.add_file("ruoyi-admin/target/oaV2-server-admin.jar", "jar");
        let done = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":second_id,"config":"package","status":0,"killed":false}).to_string() };
        events(&[done.clone()], &mock.invocation());
        let runs: Vec<_> = mock.configuration_runs().iter().map(|r| r.1.clone()).collect();
        assert_eq!(runs, vec!["package", "package", "app"]);
        let all_runs = mock.configuration_runs();
        assert!(!all_runs[0].3 && !all_runs[1].3, "package 辅助命令不调试");
        assert!(all_runs[2].3, "package 后的 app 入口必须请求 Java 调试器");
        let s = read("/project").unwrap();
        assert!(s.package_running.is_none() && !s.start_after_package && !s.jar_stale);
        assert!(s.pending_run.is_some());
        events(&[done], &mock.invocation());
        assert_eq!(mock.configuration_runs().len(), 3, "重复完成事件不能启动第二次 app");
    }

    #[test]
    fn debug_java_external_or_manual_jar_is_not_replaced_or_packaged() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java"]);
        mock.add_project("/project");
        mock.add_file("ruoyi-admin/pom.xml", "<project><artifactId>oaV2-server-admin</artifactId></project>");
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        let p = mock.invocation().project().unwrap();
        for jar in ["C:/External/manual.jar", "/other/manual.jar", "libs/manual.jar"] {
            let mut c = crate::tests::config();
            c.engine = "debug".into();
            c.launch = "java".into();
            c.pom = "ruoyi-admin/pom.xml".into();
            c.java_args = vec!["-jar".into(), jar.into()];
            c.jvm_args.clear();
            save("/project", &c).unwrap();
            assert!(prepare_debug_launch(&p, "/project", &c).unwrap().is_none(), "{jar} 不能触发替换或打包");
            assert!(mock.configuration_runs().is_empty(), "{jar}");
            let entries = configs("/project", &c, &["-javaagent:C:/Echo/echo-agent.jar".into()]).unwrap();
            assert!(entries[0].args.contains(&jar.to_owned()), "手选 JAR 路径必须原样保留: {jar}");
        }
        // 项目内绝对路径指向已配置模块的 target 产物仍按项目根解析，可自动打包。
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "ruoyi-admin/pom.xml".into();
        c.java_args = vec!["-jar".into(), "/project/ruoyi-admin/target/oaV2-server-admin.jar".into()];
        c.jvm_args.clear();
        save("/project", &c).unwrap();
        assert!(prepare_debug_launch(&p, "/project", &c).unwrap().is_some());
    }

    #[test]
    fn ordinary_compile_for_debug_java_launch_never_forces_package() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        mock.add_file("ruoyi-admin/pom.xml", "<project><artifactId>oaV2-server-admin</artifactId></project>");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "ruoyi-admin/pom.xml".into();
        c.java_args = vec!["-jar".into(), "ruoyi-admin/target/oaV2-server-admin.jar".into()];
        c.jvm_args.clear();
        c.modules = vec![Module {
            path: "ruoyi-admin".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        }];
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
        ]);
        persist("/project", &State { enabled: true, running: Some("build".into()), ..Default::default() }).unwrap();
        let done = Event::Other { kind: "run-exited".into(), data: r#"{"id":"build","config":"compile","status":0,"killed":false}"#.into() };
        events(&[done], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none());
        assert!(s.jar_stale, "编译后应记录 jar 过期供下一次运行前校验");
        assert!(s.package_running.is_none());
        assert!(mock.configuration_runs().is_empty(), "普通 compile 不得强制拉起 package");
    }

    #[test]
    fn compile_started_after_reload_adopts_request_and_reports_duration_without_success_popup() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        // 插件在 start_run 返回后、落盘 running 前被回收：只剩 compile_requested 与起始时间。
        persist("/project", &State {
            enabled: true,
            compile_requested: true,
            compile_started_at: Some(now().saturating_sub(2_400)),
            ..Default::default()
        }).unwrap();
        let started = Event::Other { kind: "run-started".into(), data: r#"{"id":"c1","config":"compile","debug":false}"#.into() };
        events(&[started], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.running.as_deref(), Some("c1"), "RunStarted 应找回丢失的编译 id");
        assert!(!s.compile_requested);
        assert!(mock.status_items()["auto"].text.contains("编译中"));

        let exited = Event::Other { kind: "run-exited".into(), data: r#"{"id":"c1","config":"compile","status":0,"killed":false}"#.into() };
        events(&[exited], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_none());
        assert_eq!(s.last_compile_ok, Some(true));
        assert!(s.last_compile_ms.unwrap_or(0) >= 2_300, "{:?}", s.last_compile_ms);
        let text = mock.status_items()["auto"].text.clone();
        assert!(text.contains("自动开") && text.contains("编译完成"), "{text}");
        assert!(mock.notifications().iter().all(|n| n.level != NotificationLevel::Info), "普通成功编译不弹通知: {:?}", mock.notifications());
    }

    #[test]
    fn unrelated_run_events_never_clear_tracked_compile_app_or_package_state() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands"]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        persist("/project", &State {
            enabled: true,
            running: Some("c1".into()),
            app_running: Some("a1".into()),
            package_running: Some("p1".into()),
            package_seq: Some(0),
            ..Default::default()
        }).unwrap();
        let other = [
            (r#"{"id":"c1","config":"app","status":0,"killed":false}"#, "app 事件不能按 id 误清编译"),
            (r#"{"id":"a1","config":"compile","status":0,"killed":false}"#, "compile 事件不能按 id 误清运行"),
            (r#"{"id":"p1","config":"app","status":0,"killed":false}"#, "app 事件不能按 id 误清打包"),
            (r#"{"id":"other","config":"compile","status":1,"killed":false}"#, "其他 compile id 不能误清当前编译"),
            (r#"{"id":"other","config":"package","status":1,"killed":false}"#, "其他 package id 不能误清当前打包"),
        ];
        for (data, reason) in other {
            events(&[Event::Other { kind: "run-exited".into(), data: data.into() }], &mock.invocation());
            let s = read("/project").unwrap();
            assert_eq!(s.running.as_deref(), Some("c1"), "{reason}");
            assert_eq!(s.app_running.as_deref(), Some("a1"), "{reason}");
            assert_eq!(s.package_running.as_deref(), Some("p1"), "{reason}");
        }
        let started = [
            r#"{"id":"c2","config":"compile","debug":false}"#,
            r#"{"id":"a2","config":"app","debug":false}"#,
        ];
        for data in started {
            events(&[Event::Other { kind: "run-started".into(), data: data.into() }], &mock.invocation());
            let s = read("/project").unwrap();
            assert_eq!(s.running.as_deref(), Some("c1"));
            assert_eq!(s.app_running.as_deref(), Some("a1"));
        }
    }

    #[test]
    fn host_refusing_compile_clears_request_and_shows_failure_without_stuck_busy() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands"]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        let p = mock.invocation().project().unwrap();
        assert!(manual(&p, &c).is_err(), "缺少 process:mvn 时宿主拒绝启动");
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && !s.compile_requested, "被拒绝后不能卡在编译中");
        assert_eq!(s.last_compile_ok, Some(false));
        assert!(mock.configuration_runs().is_empty());
        let text = mock.status_items()["auto"].text.clone();
        assert!(text.contains("自动开") && text.contains("编译失败"), "{text}");
        assert!(mock.notifications().iter().all(|n| n.level != NotificationLevel::Info));
    }

    #[test]
    fn manual_resync_clears_stuck_busy_without_stopping_processes_or_losing_history() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        persist("/project", &State {
            enabled: true,
            manual_override: Some(true),
            running: Some("build".into()),
            compile_requested: true,
            pending_run: Some("p1".into()),
            app_running: Some("a1".into()),
            package_running: Some("p2".into()),
            package_seq: Some(1),
            start_after_package: true,
            dirty_at: Some(123),
            last_compile_ok: Some(true),
            last_compile_at: Some(1_700_000_000_000),
            last_compile_ms: Some(2_345),
            jar_stale: true,
            ..Default::default()
        }).unwrap();
        let message = resync("/project").unwrap();
        assert!(message.contains("未停止"), "{message}");
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && !s.compile_requested && s.pending_run.is_none());
        assert!(s.app_running.is_none() && s.package_running.is_none() && s.package_seq.is_none());
        assert!(!s.start_after_package && s.dirty_at.is_none());
        assert!(s.enabled && s.jar_stale, "重新同步不能丢开关与既有编译结果");
        assert_eq!(s.last_compile_ok, Some(true));
        assert_eq!(s.last_compile_ms, Some(2_345));
        assert!(mock.stopped_runs().is_empty(), "重新同步入口绝不能终止进程");
        let text = mock.status_items()["auto"].text.clone();
        assert!(text.contains("自动开") && text.contains("编译完成 2.3s"), "{text}");
        assert!(ui_message_banner("/project").contains("未停止"));
    }

    #[test]
    fn status_bar_shows_compact_auto_switch_compile_result_and_details_in_tooltip() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read"]);
        persist("/project", &State {
            enabled: false,
            manual_override: Some(false),
            last_compile_ok: Some(false),
            ..Default::default()
        }).unwrap();
        refresh_status("/project").unwrap();
        let item = mock.status_items()["auto"].clone();
        assert!(item.text.contains("自动关") && item.text.contains("编译失败"), "{}", item.text);
        assert!(item.text.len() <= 128, "状态栏文本必须紧凑: {} bytes", item.text.len());
        let tooltip = item.tooltip.unwrap();
        assert!(tooltip.contains("上次编译失败") && tooltip.contains("当前动作") && tooltip.contains("重新同步"), "{tooltip}");
    }

    #[test]
    fn window_status_failure_or_wrong_window_never_publishes_global_context() {
        let mock = MockHost::install().with_capabilities(&["storage", "project.read", "project.write"]);
        mock.add_project("/project");
        mock.add_project("/other");
        let state = State {
            enabled: true,
            manual_override: Some(true),
            app_running: Some("a-live".into()),
            last_compile_ok: Some(false),
            ..Default::default()
        };
        persist("/project", &state).unwrap();

        // 有当前窗口但窗口状态项写入失败：必须提前返回，不能继续写全局 context。
        status_window_with("/project", &state, "状态项写入被拒", |_| Err("requires an invoking window".into()));
        assert!(mock.context_keys().is_empty(), "窗口状态项失败后不能发布任何上下文: {:?}", mock.context_keys());
        assert!(!mock.status_items().contains_key("auto"), "窗口状态项失败后不能写全局状态项");

        // 无窗口上下文：同样保持全局中性。
        mock.set_project_root(None);
        status_window("/project", &state, "无窗口");
        assert!(mock.context_keys().is_empty());
        assert!(!mock.status_items().contains_key("auto"));

        // 当前窗口属于其他项目：不能把 A 的状态发布到 B 窗口或全局。
        mock.set_project_root(Some("/other"));
        let other_state = State {
            enabled: false,
            manual_override: Some(false),
            last_compile_ok: Some(true),
            ..Default::default()
        };
        persist("/other", &other_state).unwrap();
        refresh_status("/other").unwrap();
        let other_text = mock.status_items()["auto"].text.clone();
        assert_eq!(mock.context_keys().get("run-state"), Some(&openidea_plugin::ContextValue::Text("idle".into())));
        status_window("/project", &state, "跨项目定时器");
        assert_eq!(mock.context_keys().get("run-state"), Some(&openidea_plugin::ContextValue::Text("idle".into())));
        assert_eq!(mock.context_keys().get("compile-state"), Some(&openidea_plugin::ContextValue::Text("ok".into())));
        assert_eq!(mock.context_keys().get("auto-enabled"), Some(&openidea_plugin::ContextValue::Flag(false)));
        assert_eq!(mock.status_items()["auto"].text, other_text);

        // 窗口与项目一致时正常发布。
        mock.set_project_root(Some("/project"));
        refresh_status("/project").unwrap();
        assert_eq!(mock.context_keys().get("run-state"), Some(&openidea_plugin::ContextValue::Text("running".into())));
        assert_eq!(mock.context_keys().get("compile-state"), Some(&openidea_plugin::ContextValue::Text("failed".into())));
        assert_eq!(mock.context_keys().get("auto-enabled"), Some(&openidea_plugin::ContextValue::Flag(true)));
        assert!(mock.status_items()["auto"].text.contains("运行中"), "{}", mock.status_items()["auto"].text);
    }

    #[test]
    fn activation_keeps_global_neutral_and_does_not_broadcast_last_project() {
        let mock = MockHost::install().with_capabilities(&["storage"]);
        persist("/project", &State {
            enabled: true,
            manual_override: Some(true),
            app_running: Some("app-1".into()),
            last_compile_ok: Some(true),
            last_compile_ms: Some(1_250),
            ..Default::default()
        }).unwrap();
        host::storage::set(ACTIVE_ROOT_KEY, "/project").unwrap();
        restore_global_status();
        let item = mock.status_items()["auto"].clone();
        assert_eq!(item.text, "Echo Hot Reload", "无归属全局必须中性，不能广播某个项目的运行/编译/开关状态");
        assert!(!item.text.contains("运行中") && !item.text.contains("自动开"));
        assert!(mock.context_keys().get("run-state").is_none());
        assert!(mock.context_keys().get("compile-state").is_none());
        assert!(mock.context_keys().get("auto-enabled").is_none());
        assert!(host::storage::get(ACTIVE_ROOT_KEY).unwrap().is_none(), "旧全局 active-root 指针应清理，不能继续决定全局状态");
    }

    #[test]
    fn canonical_roots_and_keys_prevent_collisions_and_restore_legacy_variants() {
        assert_ne!(project_key("/work/a/demo"), project_key("/work/b/demo"));
        assert_eq!(project_key("D:\\Work\\Demo"), project_key("d:/work/demo"));
        assert_eq!(project_key("D:\\Work\\Demo"), project_key("\\\\?\\D:\\work\\demo\\"));
        assert_ne!(canonical_root("/"), canonical_root(""));
        let long_a = format!("/very/long/workspace/{}/demo", "a".repeat(240));
        let long_b = format!("/very/long/workspace/{}/demo", "b".repeat(240));
        assert_ne!(project_key(&long_a), project_key(&long_b));
        assert!(scoped_key(AUTO_PREFIX, &long_a).len() <= 256, "存储键必须不超过宿主 256 字节上限");
        assert!(scoped_key("echo-builtin:project:", &long_a).len() <= 256);

        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let old = serde_json::json!({
            "enabled": false,
            "manual_override": false,
            "last_compile_ok": true,
            "last_compile_ms": 1200
        });
        host::storage::set("auto:project:D:/Old/Demo", &old.to_string()).unwrap();
        assert!(!read("D:\\Old\\Demo").unwrap().enabled);
        assert_eq!(read("d:/old/demo/").unwrap().last_compile_ms, Some(1200));
        persist("D:\\Old\\Demo", &read("D:\\Old\\Demo").unwrap()).unwrap();
        assert!(host::storage::keys("auto:project:").unwrap().iter().any(|k| k == "auto:project:d:/old/demo"));
    }

    #[test]
    fn two_projects_interleaved_events_stay_isolated_and_wrong_attribution_never_poisons_other_project() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read",
        ]);
        let a = "/work/one/demo";
        let b = "/work/two/demo";
        mock.add_project(a);
        mock.add_project(b);
        mock.set_project_root(Some(a));
        let mut ca = crate::tests::config();
        ca.engine = "debug".into();
        ca.launch = "java".into();
        let mut cb = crate::tests::config();
        cb.engine = "echo".into();
        cb.launch = "java".into();
        save(a, &ca).unwrap();
        save(b, &cb).unwrap();
        assert_ne!(project_key(a), project_key(b));

        persist(a, &State {
            enabled: true,
            manual_override: Some(true),
            app_running: Some("same-run".into()),
            last_compile_ok: Some(true),
            ..Default::default()
        }).unwrap();
        persist(b, &State {
            enabled: false,
            manual_override: Some(false),
            app_running: Some("same-run".into()),
            ..Default::default()
        }).unwrap();
        assert_eq!(read(a).unwrap().app_running.as_deref(), Some("same-run"));
        assert_eq!(read(b).unwrap().app_running.as_deref(), Some("same-run"));

        // A 退出同 id 的运行：只清 A，B 保持相同 id 的运行态和关闭的自动开关。
        let exited = Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"same-run","config":"app","status":0,"killed":false}"#.into(),
        };
        events(&[exited], &mock.invocation());
        let sa = read(a).unwrap();
        let sb = read(b).unwrap();
        assert!(sa.app_running.is_none() && sa.last_run_ok == Some(true));
        assert!(sa.enabled);
        assert_eq!(sb.app_running.as_deref(), Some("same-run"), "A 退出不能影响 B");
        assert!(!sb.enabled && sb.last_run_ok.is_none(), "B 的自动开关与运行结果不能被 A 事件改写");

        // 不同开关：切换 B 不影响 A。
        mock.set_project_root(Some(b));
        let pb = mock.invocation().project().unwrap();
        toggle(&pb, &cb).unwrap();
        assert!(read(b).unwrap().enabled);
        assert!(read(a).unwrap().enabled);

        // 错误归属：A 有待启动占位，事件却带着 B 窗口上下文投递；只能归属 A。
        persist(a, &State {
            enabled: true,
            manual_override: Some(true),
            pending_run: Some("pending".into()),
            ..Default::default()
        }).unwrap();
        persist(b, &State {
            enabled: true,
            manual_override: Some(true),
            ..Default::default()
        }).unwrap();
        mock.set_project_root(Some(b));
        let started = Event::Other {
            kind: "run-started".into(),
            data: r#"{"id":"a-owned","config":"app","debug":false}"#.into(),
        };
        events(&[started], &mock.invocation());
        assert_eq!(read(a).unwrap().app_running.as_deref(), Some("a-owned"));
        assert!(read(a).unwrap().pending_run.is_none());
        assert!(read(b).unwrap().app_running.is_none(), "B 窗口不能把 A 的启动错误记成自己运行中");
        assert_eq!(
            mock.context_keys().get("run-state"),
            Some(&openidea_plugin::ContextValue::Text("idle".into())),
            "处理 A 的事件后 B 窗口上下文仍应反映 B（空闲），不能广播 A 的运行态"
        );

        let exited_wrong = Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"a-owned","config":"app","status":0,"killed":false}"#.into(),
        };
        events(&[exited_wrong], &mock.invocation());
        assert!(read(a).unwrap().app_running.is_none());
        assert!(read(b).unwrap().app_running.is_none());

        // 定时器也按 id 找归属项目；窗口已切到 B 时不能把 A 的重定义命令发在 B 窗口。
        persist(a, &State { enabled: true, reload_pending: true, ..Default::default() }).unwrap();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let calls2 = calls.clone();
        mock.on_command("debug.reloadChangedClasses", move |_| {
            calls2.set(calls2.get() + 1);
            Ok(None)
        });
        events(&[Event::Timer(reload_timer_id(a))], &mock.invocation());
        assert!(!read(a).unwrap().reload_pending);
        assert_eq!(calls.get(), 0, "定时器窗口已切到 B，不能在 B 窗口触发 A 的重定义命令");
        assert!(mock.project_notifications().iter().any(|(root, n)| root == a && n.notification.title == "宿主热重定义未触发"));
        assert!(read(b).unwrap().app_running.is_none());

        // 旧版本存储（缺少 tracked_by 的持久化 app id）恢复后视为未确认；新 RunStarted 可接管。
        let legacy_root = "D:\\Old\\Demo";
        let legacy = serde_json::json!({
            "enabled": false,
            "manual_override": false,
            "app_running": "old-id",
            "last_compile_ok": true,
            "last_compile_ms": 2300
        });
        host::storage::set("auto:project:D:/Old/Demo", &legacy.to_string()).unwrap();
        let old_state = read(legacy_root).unwrap();
        assert!(old_state.enabled == false && old_state.last_compile_ms == Some(2300));
        assert!(stale_tracking(&old_state), "旧持久化 app id 不能当作当前已确认的运行态");
        mock.add_project(legacy_root);
        save(legacy_root, &ca).unwrap();
        mock.set_project_root(Some(legacy_root));
        assert!(run_blocked(legacy_root, false).unwrap().unwrap().contains("重新同步"));
        let restart = Event::Other {
            kind: "run-started".into(),
            data: r#"{"id":"new-id","config":"app","debug":false}"#.into(),
        };
        events(&[restart], &mock.invocation());
        let fresh = read(legacy_root).unwrap();
        assert_eq!(fresh.app_running.as_deref(), Some("new-id"));
        assert!(!stale_tracking(&fresh));
        assert_eq!(fresh.last_compile_ms, Some(2300), "旧状态里的编译历史应保留");

        // 全局恢复：任意项目运行中都不能广播到无归属全局。
        persist(a, &State { enabled: true, app_running: Some("a-live".into()), ..Default::default() }).unwrap();
        host::storage::set(ACTIVE_ROOT_KEY, a).unwrap();
        restore_global_status();
        assert_eq!(mock.status_items()["auto"].text, "Echo Hot Reload");
        assert!(mock.context_keys().get("run-state").is_none());

        // 项目关闭：清掉该项目的瞬态请求/运行 id，保留开关与编译历史；不影响其他项目。
        persist(a, &State {
            enabled: true,
            manual_override: Some(true),
            app_running: Some("a-live".into()),
            pending_run: Some("pending".into()),
            running: Some("build".into()),
            package_running: Some("pkg".into()),
            jar_stale: true,
            last_compile_ok: Some(true),
            last_compile_ms: Some(777),
            ..Default::default()
        }).unwrap();
        persist(b, &State { enabled: true, app_running: Some("b-live".into()), ..Default::default() }).unwrap();
        mock.set_project_root(None);
        let closed = Event::ProjectClosed(a.into());
        events(&[closed], &mock.invocation());
        let closed_a = read(a).unwrap();
        assert!(!closed_a.has_transient() && closed_a.last_compile_ms == Some(777) && closed_a.enabled && closed_a.jar_stale);
        assert_eq!(read(b).unwrap().app_running.as_deref(), Some("b-live"), "关闭 A 不能动 B 的运行状态");
        assert_eq!(mock.status_items()["auto"].text, "Echo Hot Reload");
        assert!(mock.context_keys().get("run-state").is_none());
    }

    #[test]
    fn autostart_refusal_reports_error_and_leaves_no_stuck_busy_state() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        // app 运行配置存在但没有 Java 调试器：package 完成后请求调试启动会被宿主拒绝，且不得降级。
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        mock.on_command("file.save", |_| Ok(None));
        persist("/project", &State {
            enabled: true,
            jar_stale: true,
            package_running: Some("pkg".into()),
            package_seq: Some(0),
            start_after_package: true,
            ..Default::default()
        }).unwrap();
        mock.add_file("app/target/app.jar", "jar");
        let done = Event::Other { kind: "run-exited".into(), data: r#"{"id":"pkg","config":"package","status":0,"killed":false}"#.into() };
        events(&[done], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.package_running.is_none() && s.pending_run.is_none() && s.app_running.is_none());
        assert_eq!(s.last_run_ok, Some(false));
        let banner = ui_message_banner("/project");
        assert!(banner.contains("自动启动失败") && banner.contains("未请求到 Java 调试器") && banner.contains("未降级"), "{banner}");
        assert!(mock.notifications_with_actions().iter().any(|n| n.notification.level == NotificationLevel::Error
            && n.actions.iter().any(|a| a.command == "run")), "失败应带可重试入口");
        assert!(mock.configuration_runs().iter().all(|r| r.1 != "app"), "调试启动失败不得降级为普通运行");
        assert!(mock.status_items()["auto"].text.contains("自动开"));

        // 补上 Java 调试器后可重试成功，且 app 启动带 debug=true。
        set_debug_app_execution(&mock);
        let p = mock.invocation().project().unwrap();
        let retry = run_service(&p, "/project", &c).unwrap().unwrap();
        assert!(retry.contains("已请求运行服务"), "{retry}");
        let app_runs: Vec<_> = mock.configuration_runs().into_iter().filter(|r| r.1 == "app").collect();
        assert_eq!(app_runs.len(), 1);
        assert!(app_runs[0].3, "重试成功后 app 入口仍必须请求 Java 调试器");
    }

    #[test]
    fn diagnose_detects_missing_and_resource_only_classes_but_skips_empty_aggregators() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.modules.push(Module {
            path: "res".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        });
        c.modules.push(Module {
            path: "agg".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        });
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("res/src/main/java/demo/Res.java", "package demo; class Res {}");
        mock.add_dir("res/target/classes");
        mock.add_file("res/target/classes/app.properties", "x=1");
        let p = mock.invocation().project().unwrap();
        let issues = diagnose(&p, "/project", &c, None).unwrap();
        assert_eq!(issues.iter().map(|i| i.module.as_str()).collect::<Vec<_>>(), vec!["app", "res"]);
        assert_eq!(issues[0].reason, "classes 目录不存在");
        assert!(issues[1].reason.contains("classes 无 class"));
        assert_eq!(diagnose(&p, "/project", &c, Some(&["res".into()])).unwrap().len(), 1);
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let issues = diagnose(&p, "/project", &c, None).unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].module, "res");
        mock.add_dir("agg/target/classes");
        assert_eq!(diagnose(&p, "/project", &c, Some(&["agg".into()])).unwrap().len(), 0, "空聚合模块不能误报");
    }

    #[test]
    fn diagnose_skips_modules_commented_out_of_parent_reactor_pom() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.modules = vec![
            Module {
                path: "ruoyi-modules/ruoyi-oaV2".into(), enabled: true, classes: vec!["target/classes".into()],
                resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
            },
            Module {
                path: "ruoyi-modules/ruoyi-generator".into(), enabled: true, classes: vec!["target/classes".into()],
                resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
            },
        ];
        mock.add_file("pom.xml", "<project><modules><module>ruoyi-modules</module></modules></project>");
        mock.add_file("ruoyi-modules/pom.xml", "<project><modules><!-- <module>ruoyi-generator</module> --><module>ruoyi-oaV2</module></modules></project>");
        mock.add_file("ruoyi-modules/ruoyi-oaV2/src/main/java/demo/Oa.java", "package demo; class Oa {}");
        mock.add_file("ruoyi-modules/ruoyi-generator/src/main/java/demo/Gen.java", "package demo; class Gen {}");
        let p = mock.invocation().project().unwrap();
        let issues = diagnose(&p, "/project", &c, None).unwrap();
        assert_eq!(issues.iter().map(|i| i.module.as_str()).collect::<Vec<_>>(), vec!["ruoyi-modules/ruoyi-oaV2"]);
        assert!(diagnose(&p, "/project", &c, Some(&["ruoyi-modules/ruoyi-generator".into()])).unwrap().is_empty());
        mock.add_file("ruoyi-modules/ruoyi-oaV2/target/classes/demo/Oa.class", "cafe");
        mock.add_dir("ruoyi-modules/ruoyi-oaV2/target/classes");
        assert!(diagnose(&p, "/project", &c, None).unwrap().is_empty(), "正常编译后未参与 reactor 的模块不能导致永久失败");
    }

    #[test]
    fn saving_skips_artifact_scan_and_explicit_check_records_facts_without_attribution() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "events"]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.modules.push(Module {
            path: "lib".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        });
        save("/project", &c).unwrap();
        persist("/project", &State { enabled: false, manual_override: Some(false), ..Default::default() }).unwrap();
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("lib/src/main/java/demo/Lib.java", "package demo; class Lib {}");
        let event = Event::FileSaved("/project/app/src/main/java/demo/App.java".into());
        events(&[event], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.compile_issues.is_empty(), "保存事件不再扫描编译产物");
        assert_eq!(s.last_compile_ok, None);
        assert!(!s.enabled && s.pending.is_empty() && s.dirty_at.is_none(), "暂停状态保存不读源码也不入队");
        let p = mock.invocation().project().unwrap();
        let checked = check(&p, "/project", &c).unwrap();
        assert!(checked.contains("编译产物异常") && checked.contains("app"), "{checked}");
        let s = read("/project").unwrap();
        assert_eq!(s.compile_issues.iter().map(|i| i.module.as_str()).collect::<Vec<_>>(), vec!["app", "lib"]);
        assert!(s.compile_issues[0].reason.contains("classes 目录不存在"));
        assert!(!s.compile_issues[0].reason.contains("删") && !s.compile_issues[0].reason.contains("清理"));
        assert_eq!(s.last_compile_ok, Some(false));
    }

    #[test]
    fn repair_uses_serial_maven_backup_recovers_classes_and_hands_off_debug_once() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let repair_args = repair_maven_args(&c.compile_args);
        assert!(!repair_args.contains(&"-T".to_string()) && !repair_args.contains(&"-pl".to_string()), "{repair_args:?}");
        assert_eq!(repair_args.last().map(String::as_str), Some("compile"));
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), args: repair_args, ..Default::default() },
        ]);
        let status_dir = "app/target/maven-status/maven-compiler-plugin/compile/default-compile";
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file(&format!("{status_dir}/inputFiles.lst"), "input-original");
        mock.add_file(&format!("{status_dir}/createdFiles.lst"), "created-original");
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let calls2 = calls.clone();
        mock.on_command("debug.reloadChangedClasses", move |_| { calls2.set(calls2.get() + 1); Ok(None) });
        let p = mock.invocation().project().unwrap();

        let checked = check(&p, "/project", &c).unwrap();
        assert!(checked.contains("编译产物异常") && checked.contains("app"), "{checked}");
        assert_eq!(read("/project").unwrap().last_compile_ok, Some(false));

        let started = repair(&p, "/project", &c).unwrap();
        assert!(started.contains("已请求"), "{started}");
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, "repair");
        assert!(!runs[0].3, "repair 辅助命令不调试");
        assert_eq!(runs[0].2, vec!["-pl".to_string(), "app".to_string(), "-am".to_string()]);
        assert_eq!(p.read_file(&format!("{status_dir}/inputFiles.lst")).unwrap(), "");
        assert_eq!(p.read_file(&format!("{status_dir}/inputFiles.lst.echo-repair-backup")).unwrap(), "input-original");
        let duplicate = repair(&p, "/project", &c).unwrap();
        assert!(duplicate.contains("正在进行中"), "{duplicate}");
        assert_eq!(mock.configuration_runs().len(), 1, "忙态必须阻止重复修复");

        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let done = Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"mock-run-0","config":"repair","status":0,"killed":false}"#.into(),
        };
        events(&[done.clone()], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true));
        assert!(s.compile_issues.is_empty() && s.repair_modules.is_empty() && s.running.is_none());
        assert!(s.dirty_at.is_none() && s.pending.is_empty());
        assert!(s.reload_pending);
        let timer = mock.fire_timer(&reload_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        assert_eq!(calls.get(), 1);
        events(&[done], &mock.invocation());
        assert_eq!(calls.get(), 1, "同批重复退出事件不能再次交接");
        assert!(mock.stopped_runs().is_empty());
    }

    #[test]
    fn repair_failure_restores_incremental_state_and_allows_retry() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        let repair_args = repair_maven_args(&c.compile_args);
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), args: repair_args, ..Default::default() },
        ]);
        let status_dir = "app/target/maven-status/maven-compiler-plugin/compile/default-compile";
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file(&format!("{status_dir}/inputFiles.lst"), "input-original");
        let p = mock.invocation().project().unwrap();
        assert!(repair(&p, "/project", &c).unwrap().contains("已请求"));
        let done = Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"mock-run-0","config":"repair","status":0,"killed":false}"#.into(),
        };
        events(&[done], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(false));
        assert_eq!(s.compile_issues.len(), 1, "退出 0 但复检无 class 不能假报成功");
        assert!(s.running.is_none() && s.repair_modules.is_empty());
        assert_eq!(p.read_file(&format!("{status_dir}/inputFiles.lst")).unwrap(), "input-original");
        assert!(mock.notifications().iter().any(|n| n.body.contains("修复失败")));
        assert!(mock.timers().is_empty(), "失败不能交接宿主重定义");

        assert!(repair(&p, "/project", &c).unwrap().contains("已请求"));
        assert_eq!(mock.configuration_runs().len(), 2, "失败后可重试");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let ok = Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"mock-run-1","config":"repair","status":0,"killed":false}"#.into(),
        };
        events(&[ok], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true));
        assert!(s.compile_issues.is_empty());
    }

    #[test]
    fn repair_uses_only_current_abnormal_modules_and_single_pl_without_stale_cache() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.compile_args = vec![
            "-T".into(), "1C".into(), "-pl".into(), "app".into(), "-pl".into(), "old".into(),
            "--projects=legacy".into(), "-am".into(), "-DskipTests".into(), "compile".into(),
        ];
        c.modules.push(Module {
            path: "lib".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        });
        save("/project", &c).unwrap();
        let repair_args = repair_maven_args(&c.compile_args);
        assert!(repair_args.iter().all(|a| a != "-T" && a != "-pl" && a != "-am"
            && !a.starts_with("-pl") && !a.starts_with("--projects") && a != "old" && a != "legacy"), "{repair_args:?}");
        assert_eq!(repair_args, vec!["-DskipTests".to_string(), "compile".to_string()]);
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), args: repair_args, ..Default::default() },
        ]);
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        mock.add_file("lib/src/main/java/demo/Lib.java", "package demo; class Lib {}");
        let lib_status = "lib/target/maven-status/maven-compiler-plugin/compile/default-compile/inputFiles.lst";
        let app_status = "app/target/maven-status/maven-compiler-plugin/compile/default-compile/inputFiles.lst";
        mock.add_file(lib_status, "lib-original");
        mock.add_file(app_status, "app-original");
        persist("/project", &State {
            enabled: true,
            repair_modules: vec!["app".into()],
            ..Default::default()
        }).unwrap();
        let p = mock.invocation().project().unwrap();
        assert!(repair(&p, "/project", &c).unwrap().contains("已请求"));
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].2, vec!["-pl".to_string(), "lib".to_string(), "-am".to_string()]);
        let s = read("/project").unwrap();
        assert_eq!(s.repair_modules, vec!["lib".to_string()]);
        assert_eq!(p.read_file(lib_status).unwrap(), "");
        assert_eq!(p.read_file(app_status).unwrap(), "app-original", "只允许清空当前异常模块的增量状态");
        assert_eq!(p.read_file(&format!("{lib_status}.echo-repair-backup")).unwrap(), "lib-original");
    }

    #[test]
    fn repair_host_refusal_restores_backups_and_clears_busy_state_for_retry() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands",
        ]);
        mock.set_project_root(Some("/project"));
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        let repair_args = repair_maven_args(&c.compile_args);
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
        ]);
        let status_file = "app/target/maven-status/maven-compiler-plugin/compile/default-compile/inputFiles.lst";
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file(status_file, "original");
        let p = mock.invocation().project().unwrap();
        persist("/project", &State {
            enabled: true,
            repair_modules: vec!["stale".into()],
            ..Default::default()
        }).unwrap();
        assert!(repair(&p, "/project", &c).is_err());
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && !s.compile_requested && s.repair_modules.is_empty());
        assert_eq!(s.last_compile_ok, Some(false));
        assert_eq!(p.read_file(status_file).unwrap(), "original", "宿主拒绝启动后必须恢复原增量状态");
        assert!(!mock.status_items()["auto"].text.contains("编译中"));
        assert!(repair(&p, "/project", &c).is_err(), "仍缺少 process:mvn/repair 配置时不能卡在忙态");
        assert!(read("/project").unwrap().running.is_none() && !read("/project").unwrap().compile_requested);
        let _ = repair_args;
    }

    #[test]
    fn repair_merges_saves_during_repair_and_keeps_auto_toggle() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), ..Default::default() },
        ]);
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        let p = mock.invocation().project().unwrap();
        assert!(repair(&p, "/project", &c).unwrap().contains("已请求"));
        assert!(manual(&p, &c).unwrap().unwrap().contains("正在进行中"));
        let saved = Event::FileSaved("/project/app/src/main/java/demo/App.java".into());
        events(&[saved], &mock.invocation());
        let mid = read("/project").unwrap();
        assert!(mid.enabled, "修复期间保持自动开关");
        assert!(mid.pending.iter().any(|path| path.ends_with("App.java")));
        assert!(mid.dirty_at.is_some());
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let done = openidea_plugin::RunExited { id: "mock-run-0".into(), config: "repair".into(), status: Some(0), killed: false };
        process_exited("/project", &done, true).unwrap();
        let s = read("/project").unwrap();
        assert!(s.enabled && s.last_compile_ok == Some(true) && s.compile_issues.is_empty());
        assert!(s.dirty_at.is_some() && !s.pending.is_empty(), "修复期间保存必须合并为后续编译");
    }

    #[test]
    fn compile_output_issues_are_isolated_per_project() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        let a = "/work/one/demo";
        let b = "/work/two/demo";
        mock.set_project_root(Some(a));
        mock.add_project(b);
        let c = crate::tests::config();
        save(a, &c).unwrap();
        save(b, &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), ..Default::default() },
        ]);
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        persist(b, &State {
            enabled: false,
            manual_override: Some(false),
            compile_issues: vec![CompileIssue { module: "lib".into(), classes: "lib/target/classes".into(), reason: "classes 目录不存在".into(), stale_old: None, stale_new: None }],
            ..Default::default()
        }).unwrap();
        let p = mock.invocation().project().unwrap();
        assert!(repair(&p, a, &c).unwrap().contains("已请求"));
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let done = openidea_plugin::RunExited { id: "mock-run-0".into(), config: "repair".into(), status: Some(0), killed: false };
        process_exited(a, &done, true).unwrap();
        let sa = read(a).unwrap();
        assert!(sa.compile_issues.is_empty() && sa.last_compile_ok == Some(true));
        let sb = read(b).unwrap();
        assert!(!sb.enabled, "A 修复不能改 B 自动开关");
        assert_eq!(sb.compile_issues, vec![CompileIssue { module: "lib".into(), classes: "lib/target/classes".into(), reason: "classes 目录不存在".into(), stale_old: None, stale_new: None }]);
        assert_eq!(sb.last_compile_ok, None);
    }

    #[test]
    fn diagnose_reports_same_name_moved_package_stale_artifact_with_old_and_new_paths() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        let c = crate::tests::config();
        let source = "app/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java";
        let old_class = "app/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class";
        let new_class = "app/target/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class";
        mock.add_file(source, "/* package ignored.old; */\n// package also.ignored;\npackage org.dromara.system.service.impl;\npublic class TemplateConstructionServiceImpl {}");
        mock.add_dir("app/target/classes");
        mock.add_file(old_class, "old-class");
        mock.add_file(new_class, "new-class");
        let p = mock.invocation().project().unwrap();
        let issues = diagnose(&p, "/project", &c, None).unwrap();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].module, "app");
        assert_eq!(issues[0].stale_old.as_deref(), Some(old_class));
        assert_eq!(issues[0].stale_new.as_deref(), Some(new_class));
        assert!(issues[0].reason.contains(old_class) && issues[0].reason.contains(new_class), "{}", issues[0].reason);
        assert!(issues[0].reason.contains("组织") || issues[0].reason.contains("org.dromara.system.service.impl"), "{}", issues[0].reason);
    }

    #[test]
    fn windows_case_only_package_paths_share_one_artifact_slot() {
        let old = "app/target/classes/org/dromara/oa/biz/jjv3/jjcontact/impl/JjContactBizImpl.class";
        let new = "app/target/classes/org/dromara/oa/biz/jjV3/jjContact/impl/JjContactBizImpl.class";
        assert!(same_artifact_slot("C:/project", old, new));
        assert!(same_artifact_slot("\\\\?\\D:\\workspace\\project", old, new));
        assert!(same_artifact_slot("//server/share/project", old, new));
        assert!(!same_artifact_slot("/project", old, new));
        assert!(!same_artifact_slot("C:/project", old, "app/target/classes/org/dromara/oa/biz/other/JjContactBizImpl.class"));
    }

    #[test]
    fn diagnose_windows_case_only_package_change_is_not_stale_artifact() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        let root = "C:/project";
        mock.set_project_root(Some(root));
        let c = crate::tests::config();
        // MockHost 的文件读取区分大小写；Windows 根下的 rel_from_abs 会折叠为小写，故用旧目录拼写做读取键。
        let source = "app/src/main/java/org/dromara/oa/biz/jjv3/jjcontact/impl/jjcontactimpl.java";
        let old_class = "app/target/classes/org/dromara/oa/biz/jjv3/jjcontact/impl/jjcontactimpl.class";
        let new_class = "app/target/classes/org/dromara/oa/biz/jjV3/jjContact/impl/jjcontactimpl.class";
        mock.add_file(source, "package org.dromara.oa.biz.jjV3.jjContact.impl; public class jjcontactimpl {}");
        mock.add_dir("app/target/classes");
        // 同时放入两个路径，模拟 Windows 上 exists(旧大小写) 与 exists(新大小写) 都命中同一 class。
        mock.add_file(old_class, "same-class");
        mock.add_file(new_class, "same-class");
        let p = mock.invocation().project().unwrap();
        assert!(p.exists(old_class).unwrap(), "旧拼写应能被 Windows exists 命中");
        assert!(p.exists(new_class).unwrap(), "新拼写应能被 exists 命中");
        assert_eq!(p.find_files("app/src/main/java/**/*.java", 10).unwrap().len(), 1, "源码应被找到");
        assert!(p.read_file(source).unwrap().contains("jjV3"), "声明大小写必须保留用于对比");
        let sources = module_java_sources(&p, root, "app").unwrap();
        assert_eq!(sources, vec![source.to_string()], "诊断源码列表应保留模块相对路径");
        let info = module_source_info(&p, "app", "app/target/classes", &sources[0]).expect("源码应能推导 class 路径");
        assert_eq!(info.old_class, old_class);
        assert_eq!(info.new_class.as_deref(), Some(new_class));
        let issues = diagnose(&p, root, &c, None).unwrap();
        assert!(issues.is_empty(), "仅大小写不同的 package 不是同名迁包残留：{issues:?}");
    }

    #[test]
    fn diagnose_ignores_commented_out_java_file() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        let root = "/project";
        mock.set_project_root(Some(root));
        let c = crate::tests::config();
        let active_source = "app/src/main/java/demo/Active.java";
        let active_class = "app/target/classes/demo/Active.class";
        let commented_source = "app/src/main/java/demo/MrpHeaderStrategy.java";
        mock.add_file(active_source, "package demo; public class Active {}");
        mock.add_file(commented_source, "/*\npackage demo;\npublic class MrpHeaderStrategy {}\n*/");
        mock.add_dir("app/target/classes");
        mock.add_file(active_class, "cafe");
        let p = mock.invocation().project().unwrap();
        let info = module_source_info(&p, "app", "app/target/classes", commented_source).expect("源码信息应返回");
        assert_eq!(info.declared_package, None);
        assert_eq!(info.new_class, None);
        let issues = diagnose(&p, root, &c, None).unwrap();
        assert!(issues.is_empty(), "整文件被注释不应误报缺少默认包 class：{issues:?}");
    }

    #[test]
    fn diagnose_case_only_package_change_remains_stale_on_case_sensitive_filesystem() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        let root = "/project";
        mock.set_project_root(Some(root));
        let c = crate::tests::config();
        // 源码仍留在旧目录，目标新路径也已有 class；在区分大小写的文件系统上是真实的同名迁包残留。
        let source = "app/src/main/java/org/dromara/oa/biz/jjv3/jjcontact/impl/JjContactBizImpl.java";
        let old_class = "app/target/classes/org/dromara/oa/biz/jjv3/jjcontact/impl/JjContactBizImpl.class";
        let new_class = "app/target/classes/org/dromara/oa/biz/jjV3/jjContact/impl/JjContactBizImpl.class";
        mock.add_file(source, "package org.dromara.oa.biz.jjV3.jjContact.impl; public class JjContactBizImpl {}");
        mock.add_dir("app/target/classes");
        mock.add_file(old_class, "old-class");
        mock.add_file(new_class, "new-class");
        let p = mock.invocation().project().unwrap();
        let issues = diagnose(&p, root, &c, None).unwrap();
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].stale_old.as_deref(), Some(old_class));
        assert_eq!(issues[0].stale_new.as_deref(), Some(new_class));
    }

    #[test]
    fn diagnose_ignores_legitimate_same_name_generated_inner_comments_and_no_package() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.modules.push(Module {
            path: "legit".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        });
        mock.add_file("legit/src/main/java/a/Foo.java", "package a; public class Foo {}");
        mock.add_file("legit/src/main/java/b/Foo.java", "package b; public class Foo {}");
        mock.add_dir("legit/target/classes");
        mock.add_file("legit/target/classes/a/Foo.class", "a");
        mock.add_file("legit/target/classes/b/Foo.class", "b");
        mock.add_file("legit/target/classes/a/Foo$Inner.class", "inner");
        mock.add_file("legit/target/generated-sources/apt/c/Generated.java", "package c; public class Generated {}");
        mock.add_file("legit/target/classes/c/Generated.class", "generated");
        mock.add_file("legit/src/main/java/NoPkg.java", "/* package commented.out; */ class NoPkg {}");
        mock.add_file("legit/target/classes/NoPkg.class", "nopkg");
        mock.add_file("legit/src/main/java/bad/Broken.java", "package broken");
        mock.add_file("legit/target/classes/bad/Broken.class", "old-uncertain");
        let p = mock.invocation().project().unwrap();
        let issues = diagnose(&p, "/project", &c, Some(&["legit".into()])).unwrap();
        assert!(issues.is_empty(), "合法同名/生成源码/内部类/注释/无包/无法确认不能误报：{issues:?}");
    }

    #[test]
    fn stale_package_blocks_preflight_and_repair_backs_up_then_cleans_only_module_and_repackages_jar() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.java_args = vec!["-jar".into(), "app/target/app.jar".into()];
        c.jvm_args.clear();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), args: vec!["-DskipTests".into(), "package".into()], ..Default::default() },
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), args: repair_maven_args(&c.compile_args), ..Default::default() },
            PluginRunConfiguration { id: "repair-clean".into(), program: "mvn".into(), args: repair_clean_maven_args(&c.compile_args), ..Default::default() },
        ]);
        let source = "app/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java";
        let old_class = "app/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class";
        let new_class = "app/target/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class";
        mock.add_file(source, "package org.dromara.system.service.impl; public class TemplateConstructionServiceImpl {}");
        mock.add_dir("app/target/classes");
        mock.add_file(old_class, "cafe");
        mock.add_file(new_class, "new");
        mock.add_file("app/pom.xml", "<project><modelVersion>4.0.0</modelVersion></project>");
        let p = mock.invocation().project().unwrap();

        let blocked = preflight_run(&p, "/project", &c).unwrap().expect("运行前必须拦截同名迁包残留");
        assert!(blocked.contains("app") && blocked.contains(old_class) && blocked.contains(new_class), "{blocked}");
        assert_eq!(read("/project").unwrap().last_compile_ok, Some(false));
        assert!(prepare_debug_launch(&p, "/project", &c).is_err(), "打包前也必须拦截");
        assert!(mock.configuration_runs().is_empty(), "拦截时不得启动 package/app");

        // 用户未确认（Mock 默认取消）时不备份、不清增量、不启动重建。
        assert!(repair(&p, "/project", &c).is_err());
        assert!(mock.configuration_runs().is_empty());
        assert!(!p.exists(".echo-agent/repair-backup").unwrap());

        mock.answer_next_prompt(Some(&["ok"]));
        let started = repair(&p, "/project", &c).unwrap();
        assert!(started.contains("修复编译已请求"), "{started}");
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, "repair-clean");
        assert_eq!(runs[0].2, vec!["-pl".to_string(), "app".to_string(), "clean".to_string()], "仅允许动态 -pl 具体迁包模块 clean，严禁 -am 或全局 clean");
        assert_eq!(
            p.read_file(".echo-agent/repair-backup/app/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class.hex").unwrap(),
            "63616665",
            "旧产物字节必须备份隔离"
        );
        let s = read("/project").unwrap();
        assert!(s.repair_clean && s.running.is_some() && s.repair_modules == vec!["app".to_string()]);

        // 清理仅完成模块级 clean；成功后必须单独启动普通 -pl 异常模块 -am 重新编译（含依赖）。
        let clean_done = openidea_plugin::RunExited { id: runs[0].0.clone(), config: "repair-clean".into(), status: Some(0), killed: false };
        process_exited("/project", &clean_done, true).unwrap();
        let after_clean = read("/project").unwrap();
        assert!(!after_clean.repair_clean && after_clean.running.is_some(), "清理后必须进入普通重新编译阶段");
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!(runs[1].1, "repair");
        assert_eq!(runs[1].2, vec!["-pl".to_string(), "app".to_string(), "-am".to_string()], "清理后普通修复必须带 -am 重建依赖");
        assert_eq!(after_clean.repair_modules, vec!["app".to_string()]);

        // 模拟重新编译后源码声明与现存旧路径一致，复检通过；应自动重打启动 JAR。
        mock.add_file(source, "package org.dromara.oaV2.service.templateConstruction.impl; public class TemplateConstructionServiceImpl {}");
        let repair_done = openidea_plugin::RunExited { id: runs[1].0.clone(), config: "repair".into(), status: Some(0), killed: false };
        process_exited("/project", &repair_done, true).unwrap();
        let after_repair = read("/project").unwrap();
        assert_eq!(after_repair.last_compile_ok, Some(true), "复检通过才可报成功");
        assert!(after_repair.repair_clean == false && after_repair.jar_stale, "修复后启动 JAR 必须视为过期并重打");
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 3, "{runs:?}");
        assert_eq!(runs[2].1, "package");
        mock.add_file("app/target/app.jar", "jar");
        let pkg_done = openidea_plugin::RunExited { id: runs[2].0.clone(), config: "package".into(), status: Some(0), killed: false };
        process_exited("/project", &pkg_done, true).unwrap();
        assert!(!read("/project").unwrap().jar_stale, "重打启动 JAR 成功后才清除 jar_stale");
    }

    #[test]
    fn compile_exit_zero_with_stale_package_never_hands_off_to_host() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        let source = "app/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java";
        mock.add_file(source, "package org.dromara.system.service.impl; public class TemplateConstructionServiceImpl {}");
        mock.add_dir("app/target/classes");
        mock.add_file("app/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class", "old");
        mock.add_file("app/target/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class", "new");
        persist("/project", &State {
            enabled: true,
            running: Some("c1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([format!("/project/{source}")]),
            ..Default::default()
        }).unwrap();
        let done = openidea_plugin::RunExited { id: "c1".into(), config: "compile".into(), status: Some(0), killed: false };
        process_exited("/project", &done, true).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(false), "退出 0 但发现同名迁包残留不得报成功");
        assert!(s.compile_issues.iter().any(|i| i.stale_old.is_some() && i.stale_new.is_some()));
        assert!(mock.timers().is_empty(), "产物异常必须拦截宿主重定义交接");
    }

    #[test]
    fn mixed_issues_clean_only_confirmed_stale_modules_then_rebuild_all_with_am() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.modules.push(Module {
            path: "lib".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        });
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), args: repair_maven_args(&c.compile_args), ..Default::default() },
            PluginRunConfiguration { id: "repair-clean".into(), program: "mvn".into(), args: repair_clean_maven_args(&c.compile_args), ..Default::default() },
        ]);
        let source = "app/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java";
        let old_class = "app/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class";
        let new_class = "app/target/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class";
        mock.add_file(source, "package org.dromara.system.service.impl; public class TemplateConstructionServiceImpl {}");
        mock.add_file("app/pom.xml", "<project><modelVersion>4.0.0</modelVersion></project>");
        mock.add_file("lib/pom.xml", "<project><modelVersion>4.0.0</modelVersion></project>");
        mock.add_dir("app/target/classes");
        mock.add_file(old_class, "old");
        mock.add_file(new_class, "new");
        mock.add_file("lib/src/main/java/demo/Lib.java", "package demo; class Lib {}");
        let p = mock.invocation().project().unwrap();
        mock.answer_next_prompt(Some(&["ok"]));
        assert!(repair(&p, "/project", &c).unwrap().contains("已请求"));
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, "repair-clean");
        assert_eq!(runs[0].2, vec!["-pl".to_string(), "app".to_string(), "clean".to_string()], "混合问题只能 clean 确认的迁包模块 app");
        let clean_done = openidea_plugin::RunExited { id: runs[0].0.clone(), config: "repair-clean".into(), status: Some(0), killed: false };
        process_exited("/project", &clean_done, true).unwrap();
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!(runs[1].1, "repair");
        assert_eq!(runs[1].2, vec!["-pl".to_string(), "app,lib".to_string(), "-am".to_string()], "普通重建必须覆盖全部异常模块并带 -am");
        mock.add_file(source, "package org.dromara.oaV2.service.templateConstruction.impl; public class TemplateConstructionServiceImpl {}");
        mock.add_file("lib/target/classes/demo/Lib.class", "cafe");
        mock.add_dir("lib/target/classes");
        let repair_done = openidea_plugin::RunExited { id: runs[1].0.clone(), config: "repair".into(), status: Some(0), killed: false };
        process_exited("/project", &repair_done, true).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true));
        assert!(s.compile_issues.is_empty() && s.running.is_none() && s.repair_modules.is_empty());
    }

    #[test]
    fn repair_clean_refuses_aggregator_or_unreliable_scope_without_backup_or_start() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.modules = vec![Module {
            path: "agg".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        }];
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), args: repair_maven_args(&c.compile_args), ..Default::default() },
            PluginRunConfiguration { id: "repair-clean".into(), program: "mvn".into(), args: repair_clean_maven_args(&c.compile_args), ..Default::default() },
        ]);
        mock.add_file("pom.xml", "<project><modules><module>agg</module></modules></project>");
        mock.add_file("agg/pom.xml", "<project><modelVersion>4.0.0</modelVersion><packaging>pom</packaging></project>");
        let source = "agg/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java";
        let old_class = "agg/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class";
        let new_class = "agg/target/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class";
        mock.add_file(source, "package org.dromara.system.service.impl; public class TemplateConstructionServiceImpl {}");
        mock.add_dir("agg/target/classes");
        mock.add_file(old_class, "old");
        mock.add_file(new_class, "new");
        let p = mock.invocation().project().unwrap();
        let err = repair(&p, "/project", &c).unwrap_err().to_string();
        assert!(err.contains("聚合模块"), "{err}");
        assert!(mock.configuration_runs().is_empty(), "不可靠范围必须拒绝启动 clean");
        assert!(!p.exists(".echo-agent/repair-backup").unwrap(), "拒绝时不得备份或改动产物");
    }

    #[test]
    fn repair_clean_failure_clears_busy_state_and_allows_retry() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "repair".into(), program: "mvn".into(), args: repair_maven_args(&c.compile_args), ..Default::default() },
            PluginRunConfiguration { id: "repair-clean".into(), program: "mvn".into(), args: repair_clean_maven_args(&c.compile_args), ..Default::default() },
        ]);
        let source = "app/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java";
        let old_class = "app/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class";
        let new_class = "app/target/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class";
        mock.add_file(source, "package org.dromara.system.service.impl; public class TemplateConstructionServiceImpl {}");
        mock.add_file("app/pom.xml", "<project><modelVersion>4.0.0</modelVersion></project>");
        mock.add_dir("app/target/classes");
        mock.add_file(old_class, "old");
        mock.add_file(new_class, "new");
        let p = mock.invocation().project().unwrap();
        mock.answer_next_prompt(Some(&["ok"]));
        assert!(repair(&p, "/project", &c).unwrap().contains("已请求"));
        let runs = mock.configuration_runs();
        let failed = openidea_plugin::RunExited { id: runs[0].0.clone(), config: "repair-clean".into(), status: Some(1), killed: false };
        process_exited("/project", &failed, true).unwrap();
        let s = read("/project").unwrap();
        assert!(s.running.is_none() && s.repair_modules.is_empty() && !s.repair_clean);
        assert_eq!(s.last_compile_ok, Some(false));
        assert_eq!(mock.configuration_runs().len(), 1, "clean 失败不得启动后续普通重建");
        mock.answer_next_prompt(Some(&["ok"]));
        assert!(repair(&p, "/project", &c).unwrap().contains("已请求"));
        assert_eq!(mock.configuration_runs().len(), 2, "失败后必须可重试");
        assert_eq!(mock.configuration_runs()[1].1, "repair-clean");
    }

    #[test]
    fn validate_repair_clean_modules_rejects_empty_root_traversal_wildcard_exclusions_and_non_current() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        let c = crate::tests::config();
        mock.add_file("pom.xml", "<project><modules><module>app</module></modules></project>");
        mock.add_file("app/pom.xml", "<project><modelVersion>4.0.0</modelVersion></project>");
        let p = mock.invocation().project().unwrap();
        let issues = vec![CompileIssue {
            module: "app".into(), classes: "app/target/classes".into(), reason: "同名迁包残留".into(),
            stale_old: Some("app/target/classes/old/A.class".into()),
            stale_new: Some("app/target/classes/new/A.class".into()),
        }];
        assert_eq!(validate_repair_clean_modules(&p, &c, &issues, &["app".into()]).unwrap(), vec!["app"]);
        for bad in ["", ".", "/", "..", "../app", "app/..", "!app", "app/*", "app,lib", "-am", "other", "app/"] {
            assert!(
                validate_repair_clean_modules(&p, &c, &issues, &[bad.into()]).is_err(),
                "必须拒绝不可靠清理参数：{bad:?}"
            );
        }
        assert!(validate_repair_clean_modules(&p, &c, &issues, &[]).is_err());
        let mut no_stale = issues.clone();
        no_stale[0].stale_old = None;
        assert!(validate_repair_clean_modules(&p, &c, &no_stale, &["app".into()]).is_err(), "非本次迁包模块不得进入 clean 范围");
    }

    fn set_debug_run_configurations(mock: &MockHost, configs: Vec<PluginRunConfiguration>) {
        let configs = configs.into_iter().map(|config| {
            let debugger = if config.id == "app" {
                Some(openidea_plugin::Debugger::Launch { language: "java".into() })
            } else {
                None
            };
            openidea_plugin::PluginExecutionConfiguration {
                launch: openidea_plugin::PluginLaunchConfiguration { config, env: Vec::new(), debugger },
                output_mode: Default::default(),
            }
        }).collect();
        mock.set_execution_configurations(configs);
    }

    fn set_debug_app_execution(mock: &MockHost) {
        set_debug_run_configurations(mock, vec![
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
    }

    fn debug_project_with_app(mock: &MockHost) -> Config {
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        set_debug_run_configurations(mock, vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        c
    }

    fn compile_ok_event(id: &str) -> Event {
        Event::Other {
            kind: "run-exited".into(),
            data: serde_json::json!({"id":id,"config":"compile","status":0,"killed":false}).to_string(),
        }
    }

    #[test]
    fn capture_and_analyze_detects_structural_change_and_ignores_method_body_only() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let c = crate::tests::config();
        let source = "package demo;\npublic class App { private int value; public void run() {} class Inner {} }";
        mock.add_file("app/src/main/java/demo/App.java", source);
        let class_rel = "app/target/classes/demo/App.class";
        let inner_rel = "app/target/classes/demo/App$Inner.class";
        let old = abi::test_class("demo/App", &[("value", "I", 0x0002)], &[("run", "()V", 0x0001)]);
        let inner = abi::test_class("demo/App$Inner", &[], &[]);
        mock.add_file_bytes(class_rel, &old);
        mock.add_file_bytes(inner_rel, &inner);
        let p = mock.invocation().project().unwrap();
        let mut s = State {
            enabled: true,
            pending: BTreeSet::from(["/project/app/src/main/java/demo/App.java".to_owned()]),
            ..Default::default()
        };
        capture_change_baseline(&p, "/project", &c, &mut s);
        assert!(s.abi_candidates.iter().any(|item| item == class_rel), "{:?}", s.abi_candidates);
        assert!(s.abi_candidates.iter().any(|item| item == inner_rel), "{:?}", s.abi_candidates);
        assert_eq!(s.abi_before.get(class_rel).map(String::as_str), Some(abi::class_abi(&old).unwrap().text.as_str()));

        // 只改方法体：ABI 相同，不需要重启。
        analyze_changes(&p, "/project", &mut s);
        assert!(s.abi_before.is_empty() && s.abi_candidates.is_empty());

        // 重新记录基线后新增方法：必须判定为结构变更。
        s.pending = BTreeSet::from(["/project/app/src/main/java/demo/App.java".to_owned()]);
        capture_change_baseline(&p, "/project", &c, &mut s);
        let changed = abi::test_class(
            "demo/App",
            &[("value", "I", 0x0002)],
            &[("run", "()V", 0x0001), ("effectiveOaPurpose", "(Ljava/lang/String;)Ljava/lang/String;", 0x000a)],
        );
        mock.add_file_bytes(class_rel, &changed);
        let report = analyze_changes(&p, "/project", &mut s);
        assert!(report.requires_restart);
        assert!(report.summary.contains("新增方法 effectiveOaPurpose(java.lang.String)"), "{}", report.summary);
        assert!(s.last_change.as_deref().unwrap_or("").contains("结构/资源变更需重启"));
        // 未变化的嵌套类不应产生误报。
        assert!(!report.summary.contains("App$Inner"), "{}", report.summary);
    }

    #[test]
    fn resource_change_requires_restart() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("app/src/main/resources/mapper/X.xml", "<mapper/>");
        let p = mock.invocation().project().unwrap();
        let mut s = State {
            enabled: true,
            pending_resources: BTreeSet::from(["/project/app/src/main/resources/mapper/X.xml".to_owned()]),
            ..Default::default()
        };
        let report = analyze_changes(&p, "/project", &mut s);
        assert!(report.requires_restart);
        assert!(report.summary.contains("资源变更 app/src/main/resources/mapper/X.xml"), "{}", report.summary);
        assert!(s.pending_resources.is_empty());
    }

    fn resource_sync_mock(engine: &str, agent_mode: &str) -> (MockHost, Config, Project) {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn",
        ]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = engine.into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.on_command("file.save", |_| Ok(None));
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "javac".into(), program: "java".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        mock.add_file("pom.xml", "<project><modules><module>app</module></modules></project>");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file(
            ".echo-agent/status.json",
            &serde_json::json!({
                "engine":"echo","mode":agent_mode,"session":"agent-s1","pid":"4321","state":"ready",
                "updated_at": 1_700_000_000_000u64, "request_target":"","request_seq":0
            }).to_string(),
        );
        let p = mock.invocation().project().unwrap();
        (mock, c, p)
    }

    fn queue_resources(root: &str, paths: &[&str]) {
        let mut s = read(root).unwrap();
        s.enabled = true;
        s.pending_resources = paths.iter().map(|p| (*p).to_owned()).collect();
        persist(root, &s).unwrap();
    }

    #[test]
    fn pure_mapper_xml_syncs_without_maven_for_debug_and_echo_and_only_reports_effective_on_matching_receipt() {
        for (engine, mode) in [("debug", "refresh-only"), ("echo", "reload")] {
            let (mock, c, p) = resource_sync_mock(engine, mode);
            let src = "/project/app/src/main/resources/mapper/X.xml";
            mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"><select id="a">select 2</select></mapper>"#);
            mock.add_file("app/target/classes/mapper/X.xml", r#"<mapper namespace="demo.X"><select id="a">select 1</select></mapper>"#);
            queue_resources("/project", &[src]);
            let message = manual(&p, &c).unwrap().unwrap();
            assert!(message.contains("同步完成") && message.contains("未启动 Maven"), "{engine}: {message}");
            assert!(mock.configuration_runs().is_empty(), "{engine}: 纯资源同步不得启动 Maven/javac");
            assert!(p.read_file("app/target/classes/mapper/X.xml").unwrap().contains("select 2"));
            let request: serde_json::Value = serde_json::from_str(&p.read_file(".echo-agent/refresh-request.json").unwrap()).unwrap();
            assert_eq!(request["target"], "agent-s1");
            assert_eq!(request["kind"], "auto-mapper");
            let seq = request["seq"].as_u64().unwrap();
            let s = read("/project").unwrap();
            assert!(s.last_sync_only && s.last_compile_ok == Some(true), "{engine}");
            let status = view_status("/project").unwrap();
            assert!(status.contains("上次同步完成") && status.contains("未启动 Maven"), "{engine}: {status}");
            assert!(status.contains("待生效"), "{engine}: 未匹配回执前不得显示已生效: {status}");
            assert!(mock.status_items()["auto"].text.contains("同步完成"), "{engine}: {}", mock.status_items()["auto"].text);
            assert!(mock.stopped_runs().is_empty(), "{engine}: 同步不得停服");

            // 旧回执（错误 seq）不能显示已生效。
            let stale = serde_json::json!({
                "engine":"echo","mode":mode,"session":"agent-s1","pid":"4321","state":"refreshed",
                "updated_at": 1_700_000_000_100u64, "request_target":"agent-s1","request_seq":seq.saturating_sub(1),
                "message":"Spring refresh: 1 refreshed, 0 failed; MyBatis XML: 1 reloaded, 0 failed"
            });
            p.write_file(".echo-agent/status.json", &stale.to_string()).unwrap();
            assert!(view_status("/project").unwrap().contains("待生效"), "{engine}");

            // 匹配 target+seq 且真实重载 1 条才显示已生效，并给出变更到回执总耗时。
            let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 + 120;
            let receipt = serde_json::json!({
                "engine":"echo","mode":mode,"session":"agent-s1","pid":"4321","state":"refreshed",
                "updated_at": now_ms, "request_target":"agent-s1","request_seq":seq,
                "message":"Spring refresh: 1 refreshed, 0 failed; MyBatis XML: 1 reloaded, 0 failed"
            });
            p.write_file(".echo-agent/status.json", &receipt.to_string()).unwrap();
            let status = view_status("/project").unwrap();
            assert!(status.contains("已生效"), "{engine}: {status}");
            assert!(status.contains("总耗时") || status.contains("变更到回执"), "{engine}: {status}");
        }
    }

    #[test]
    fn yaml_sync_is_direct_marks_manual_restart_and_never_stops_service() {
        for (engine, mode) in [("debug", "refresh-only"), ("echo", "reload")] {
            let (mock, c, p) = resource_sync_mock(engine, mode);
            let src = "/project/app/src/main/resources/application.yml";
            mock.add_file("app/src/main/resources/application.yml", "demo:\n  value: 2\n");
            mock.add_file("app/target/classes/application.yml", "demo:\n  value: 1\n");
            queue_resources("/project", &[src]);
            let message = manual(&p, &c).unwrap().unwrap();
            assert!(message.contains("同步完成") && message.contains("未启动 Maven"), "{engine}: {message}");
            assert!(message.contains("手动重启") && message.contains("服务未停止"), "{engine}: {message}");
            assert!(mock.configuration_runs().is_empty());
            assert!(p.read_file("app/target/classes/application.yml").unwrap().contains("value: 2"));
            assert!(!p.exists(".echo-agent/refresh-request.json").unwrap(), "YAML 不触发 Mapper 刷新");
            assert!(mock.stopped_runs().is_empty());
            let status = view_status("/project").unwrap();
            assert!(status.contains("待手动重启生效"), "{engine}: {status}");
            assert!(!status.contains("已生效"), "{engine}: YAML 同步后不能误报已生效: {status}");
        }
    }

    #[test]
    fn single_mapper_xml_event_sync_records_fast_path_and_next_real_event_syncs_immediately() {
        let (mock, _c, p) = resource_sync_mock("debug", "refresh-only");
        let src = "/project/app/src/main/resources/mapper/X.xml";
        let rel_target = "app/target/classes/mapper/X.xml";
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"><select id="a">select 1</select></mapper>"#);
        mock.add_file(rel_target, r#"<mapper namespace="demo.X"><select id="a">select 0</select></mapper>"#);
        let key = path_key(src);

        // 真实保存事件 -> 防抖定时器 -> 同步单个 Mapper XML 完成。
        events(&[Event::FileSaved(src.into())], &mock.invocation());
        let first = read("/project").unwrap();
        assert!(first.running.is_none() && first.dirty_at.is_some());
        assert!(first.pending_resources.iter().any(|path| path_key(path) == key));
        assert!(mock.configuration_runs().is_empty());
        let mut due_state = read("/project").unwrap();
        due_state.dirty_at = Some(now().saturating_sub(SAVE_FAST_MS + 1));
        persist("/project", &due_state).unwrap();
        let timer = mock.fire_timer(&debounce_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        let synced = read("/project").unwrap();
        assert_eq!(synced.last_compile_ok, Some(true));
        assert!(synced.last_sync_only);
        assert!(p.read_file(rel_target).unwrap().contains("select 1"));
        assert_eq!(synced.last_single_file.as_deref(), Some(key.as_str()), "单个 Mapper XML 同步需记录源码 key");
        assert!(synced.last_compile_started_at.is_some(), "单个 Mapper XML 同步需记录开始时间");
        assert!(mock.configuration_runs().is_empty(), "纯资源同步不得启动 Maven/javac");
        let first_request: serde_json::Value = serde_json::from_str(&p.read_file(".echo-agent/refresh-request.json").unwrap()).unwrap();
        assert_eq!(first_request["target"], "agent-s1");
        assert_eq!(first_request["kind"], "auto-mapper");
        let first_seq = first_request["seq"].as_u64().unwrap();

        // 同步完成后间隔超过最小间隔，再通过真实保存事件修改同一个 Mapper：应立即同步。
        std::thread::sleep(std::time::Duration::from_millis(SAME_FILE_FAST_MIN_GAP_MS + 20));
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"><select id="a">select 2</select></mapper>"#);
        events(&[Event::FileSaved(src.into())], &mock.invocation());
        let second = read("/project").unwrap();
        assert_eq!(second.last_compile_ok, Some(true));
        assert!(second.running.is_none() && second.dirty_at.is_none(), "同一 Mapper 修改应走立即触发并完成同步");
        assert!(second.pending_resources.is_empty());
        assert!(p.read_file(rel_target).unwrap().contains("select 2"));
        assert_eq!(second.last_single_file.as_deref(), Some(key.as_str()));
        assert!(mock.configuration_runs().is_empty());
        assert!(!mock.timers().contains_key(&debounce_timer_id("/project")), "立即触发应绕开宿主防抖等待");
        let second_request: serde_json::Value = serde_json::from_str(&p.read_file(".echo-agent/refresh-request.json").unwrap()).unwrap();
        assert_eq!(second_request["target"], "agent-s1");
        assert_eq!(second_request["kind"], "auto-mapper");
        assert!(second_request["seq"].as_u64().unwrap() > first_seq, "刷新协议序号必须递增");
    }

    #[test]
    fn mapper_xml_fast_path_keeps_failure_multi_mixed_busy_missing_and_document_non_immediate() {
        let (mock, _c, p) = resource_sync_mock("debug", "refresh-only");
        let src = "/project/app/src/main/resources/mapper/X.xml";
        let other = "/project/app/src/main/resources/mapper/Y.xml";
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"><select id="a">select 1</select></mapper>"#);
        mock.add_file("app/src/main/resources/mapper/Y.xml", r#"<mapper namespace="demo.Y"><select id="a">select 1</select></mapper>"#);
        mock.add_file("app/target/classes/mapper/X.xml", r#"<mapper namespace="demo.X"><select id="a">select 0</select></mapper>"#);
        mock.add_file("app/target/classes/mapper/Y.xml", r#"<mapper namespace="demo.Y"><select id="a">select 0</select></mapper>"#);
        let src_key = path_key(src);
        let old_hash = fingerprint(&p, src).unwrap();
        let old_started = now().saturating_sub(SAME_FILE_FAST_MIN_GAP_MS + 50);

        // 上次失败时，即使仍残留旧单文件成功记录也不能立即触发。
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"><select id="a">select 2</select></mapper>"#);
        persist("/project", &State {
            enabled: true,
            fingerprints: BTreeMap::from([(src_key.clone(), old_hash)]),
            last_single_file: Some(src_key.clone()),
            last_compile_started_at: Some(old_started),
            last_compile_ok: Some(false),
            ..Default::default()
        }).unwrap();
        events(&[Event::FileSaved(src.into())], &mock.invocation());
        let failed = read("/project").unwrap();
        assert!(failed.running.is_none() && failed.dirty_at.is_some());
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));
        assert!(mock.configuration_runs().is_empty());

        let mut base = State {
            enabled: true,
            last_single_file: Some(src_key.clone()),
            last_compile_started_at: Some(old_started),
            last_compile_ok: Some(true),
            ..Default::default()
        };
        base.pending_resources = BTreeSet::from([src.to_owned(), other.to_owned()]);
        assert!(!base.single_file_fast_allowed(now()), "多资源待同步不得立即触发");
        base.pending_resources = BTreeSet::from([src.to_owned()]);
        base.pending = BTreeSet::from(["/project/app/src/main/java/demo/A.java".to_owned()]);
        assert!(!base.single_file_fast_allowed(now()), "Java 与资源混合待处理不得立即触发");
        base.pending.clear();
        base.running = Some("old-compile".into());
        assert!(!base.single_file_fast_allowed(now()), "忙时不得立即触发");
        base.running = None;
        base.pending_resources = BTreeSet::from([other.to_owned()]);
        assert!(!base.single_file_fast_allowed(now()), "不同资源不得复用上次单文件记录");

        // 文档输入不是已落盘保存：不得立即触发。
        persist("/project", &State {
            enabled: true,
            last_single_file: Some(src_key.clone()),
            last_compile_started_at: Some(old_started),
            last_compile_ok: Some(true),
            ..Default::default()
        }).unwrap();
        events(&[Event::DocumentChanged(openidea_plugin::DocumentChanged { path: src.into(), ..Default::default() })], &mock.invocation());
        let doc = read("/project").unwrap();
        assert!(doc.running.is_none() && doc.dirty_delay_ms == Some(DOCUMENT_IDLE_MS));
        assert_host_debounce_delay(&mock, "/project", doc.dirty_at.unwrap(), DOCUMENT_IDLE_MS);

        // 缺失文件指纹为 None：不得立即触发。
        let missing = "/project/app/src/main/resources/mapper/Missing.xml";
        let missing_key = path_key(missing);
        persist("/project", &State {
            enabled: true,
            fingerprints: BTreeMap::from([(missing_key.clone(), Some(123))]),
            last_single_file: Some(missing_key),
            last_compile_started_at: Some(old_started),
            last_compile_ok: Some(true),
            ..Default::default()
        }).unwrap();
        events(&[Event::FileSaved(missing.into())], &mock.invocation());
        let absent = read("/project").unwrap();
        assert!(absent.running.is_none() && absent.dirty_at.is_some());
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));
        assert!(mock.configuration_runs().is_empty());
    }

    #[test]
    fn unsafe_or_mixed_resource_cases_fall_back_to_maven_without_touching_target() {
        let cases: Vec<(&str, Vec<(&str, &str)>, &str)> = vec![
            ("placeholder", vec![("app/src/main/resources/mapper/A.xml", r#"<mapper namespace="a"><select id="x">${db}</select></mapper>"#)], "app/target/classes/mapper/A.xml"),
            ("at-placeholder", vec![("app/src/main/resources/application.yml", "demo: @value@\n")], "app/target/classes/application.yml"),
            ("non-mapper-xml", vec![("app/src/main/resources/logback.xml", "<configuration/>")], "app/target/classes/logback.xml"),
            ("mixed-kinds", vec![
                ("app/src/main/resources/mapper/A.xml", r#"<mapper namespace="a"/>"#),
                ("app/src/main/resources/application.yml", "demo: 1\n"),
            ], "app/target/classes/mapper/A.xml"),
        ];
        for (name, files, target) in cases {
            let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
            let mut paths = Vec::new();
            for (rel, text) in files {
                mock.add_file(rel, text);
                paths.push(format!("/project/{rel}"));
            }
            let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
            queue_resources("/project", &refs);
            let _ = manual(&p, &c);
            assert_eq!(mock.configuration_runs().len(), 1, "{name}: 必须回退一次原有 Maven 编译");
            assert_eq!(mock.configuration_runs()[0].1, "compile", "{name}");
            assert!(!p.exists(target).unwrap(), "{name}: 回退时不得直接写 target");
        }

        // 缺失文件、超 64 件、POM filtering 也回退 Maven。
        let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
        queue_resources("/project", &["/project/app/src/main/resources/mapper/Missing.xml"]);
        let _ = manual(&p, &c);
        assert_eq!(mock.configuration_runs().len(), 1);
        assert_eq!(mock.configuration_runs()[0].1, "compile");

        let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
        let paths: Vec<String> = (0..65).map(|i| format!("/project/app/src/main/resources/mapper/M{i}.xml")).collect();
        for i in 0..65 { mock.add_file(&format!("app/src/main/resources/mapper/M{i}.xml"), "<mapper namespace=\"m\"/>"); }
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        queue_resources("/project", &refs);
        let _ = manual(&p, &c);
        assert_eq!(mock.configuration_runs().len(), 1, "超过 64 件回退 Maven");
        assert_eq!(mock.configuration_runs()[0].1, "compile");

        let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
        mock.add_file("app/pom.xml", "<project><build><resources><resource><filtering>true</filtering></resource></resources></build></project>");
        mock.add_file("app/src/main/resources/application.yml", "demo: 1\n");
        queue_resources("/project", &["/project/app/src/main/resources/application.yml"]);
        let _ = manual(&p, &c);
        assert_eq!(mock.configuration_runs().len(), 1, "POM 疑似过滤回退 Maven");
        assert_eq!(mock.configuration_runs()[0].1, "compile");
    }

    #[test]
    fn standard_yaml_with_matching_spring_placeholders_syncs_directly() {
        let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
        let source = "spring:\n  application:\n    name: ${spring.application.name}\n  profiles:\n    active: dev\nserver:\n  port: 8080\ninfo:\n  version: ${yudao.info.version}\n  app: demo\n";
        let dest = "spring:\n  application:\n    name: ${spring.application.name}\n  profiles:\n    active: test\nserver:\n  port: 9090\ninfo:\n  version: ${yudao.info.version}\n  app: old\n";
        mock.add_file("app/src/main/resources/application.yaml", source);
        mock.add_file("app/target/classes/application.yaml", dest);
        queue_resources("/project", &["/project/app/src/main/resources/application.yaml"]);
        let message = manual(&p, &c).unwrap().unwrap();
        assert!(message.contains("同步完成") && message.contains("未启动 Maven"), "{message}");
        assert!(mock.configuration_runs().is_empty(), "占位符序列一致时不得启动 Maven");
        assert_eq!(p.read_file("app/target/classes/application.yaml").unwrap(), source);
    }

    #[test]
    fn yaml_placeholder_mismatch_maven_variables_or_expanded_output_falls_back_to_maven() {
        let source = "a: ${spring.application.name}\nb: ${yudao.info.version}\n";
        let cases: Vec<(&str, &str, &str)> = vec![
            ("different-sequence", "a: ${yudao.info.version}\nb: ${spring.application.name}\n", source),
            ("missing-placeholder", "a: ${spring.application.name}\nb: 1.0\n", source),
            ("extra-placeholder", "a: ${spring.application.name}\nb: ${yudao.info.version}\nc: ${server.port}\n", source),
            ("already-expanded", "a: demo\nb: 1.0\n", source),
            ("maven-project-variable", "a: ${project.version}\n", "a: ${project.version}\n"),
            ("custom-at-placeholder", "a: @value@\n", "a: @value@\n"),
        ];
        for (name, source_text, dest_text) in cases {
            let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
            mock.add_file("app/src/main/resources/application.yaml", source_text);
            mock.add_file("app/target/classes/application.yaml", dest_text);
            queue_resources("/project", &["/project/app/src/main/resources/application.yaml"]);
            let _ = manual(&p, &c);
            assert_eq!(mock.configuration_runs().len(), 1, "{name}: 必须回退 Maven");
            assert_eq!(mock.configuration_runs()[0].1, "compile", "{name}");
            assert_eq!(p.read_file("app/target/classes/application.yaml").unwrap(), dest_text, "{name}: 回退不得覆盖 target");
        }
    }

    #[test]
    fn mapper_xml_with_matching_mybatis_dynamic_placeholders_syncs_verbatim_and_rejects_unsafe_cases() {
        // 标准无过滤 Mapper XML 的 MyBatis 动态变量（如 ${sortingField.order}）在已有输出中保持原样时允许直接同步。
        let source = r#"<mapper namespace="demo.X"><select id="list">select * from t order by ${sortingField.order}</select></mapper>"#;
        let dest = r#"<mapper namespace="demo.X"><select id="list">select * from t order by ${sortingField.order}</select></mapper>"#;
        let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
        mock.add_file("app/src/main/resources/mapper/X.xml", source);
        mock.add_file("app/target/classes/mapper/X.xml", dest);
        queue_resources("/project", &["/project/app/src/main/resources/mapper/X.xml"]);
        let message = manual(&p, &c).unwrap().unwrap();
        assert!(message.contains("同步完成") && message.contains("未启动 Maven"), "{message}");
        assert!(mock.configuration_runs().is_empty(), "占位符序列一致的 Mapper XML 不得启动 Maven");
        assert_eq!(p.read_file("app/target/classes/mapper/X.xml").unwrap(), source, "SQL 必须原样写入，不得改变内容");
        assert_eq!(p.read_file("app/src/main/resources/mapper/X.xml").unwrap(), source, "源文件不得被改写");

        let cases: Vec<(&str, &str, &str)> = vec![
            ("expanded-output", r#"<mapper namespace="a"><select id="x">order by ${sortingField.order}</select></mapper>"#,
                r#"<mapper namespace="a"><select id="x">order by age</select></mapper>"#),
            ("different-sequence", r#"<mapper namespace="a"><select id="x">${a} ${b}</select></mapper>"#,
                r#"<mapper namespace="a"><select id="x">${b} ${a}</select></mapper>"#),
            ("missing-placeholder", r#"<mapper namespace="a"><select id="x">${a}</select></mapper>"#,
                r#"<mapper namespace="a"><select id="x">1</select></mapper>"#),
            ("extra-placeholder", r#"<mapper namespace="a"><select id="x">select 1</select></mapper>"#,
                r#"<mapper namespace="a"><select id="x">select ${x}</select></mapper>"#),
            ("maven-variable", r#"<mapper namespace="a"><select id="x">${project.version}</select></mapper>"#,
                r#"<mapper namespace="a"><select id="x">${project.version}</select></mapper>"#),
            ("at-placeholder", r#"<mapper namespace="a"><select id="x">@value@</select></mapper>"#,
                r#"<mapper namespace="a"><select id="x">@value@</select></mapper>"#),
            ("malformed-placeholder", r#"<mapper namespace="a"><select id="x">${unclosed</select></mapper>"#,
                r#"<mapper namespace="a"><select id="x">${unclosed</select></mapper>"#),
        ];
        for (name, source_text, dest_text) in cases {
            let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
            mock.add_file("app/src/main/resources/mapper/X.xml", source_text);
            mock.add_file("app/target/classes/mapper/X.xml", dest_text);
            queue_resources("/project", &["/project/app/src/main/resources/mapper/X.xml"]);
            let _ = manual(&p, &c);
            assert_eq!(mock.configuration_runs().len(), 1, "{name}: 必须回退 Maven");
            assert_eq!(mock.configuration_runs()[0].1, "compile", "{name}");
            assert_eq!(p.read_file("app/target/classes/mapper/X.xml").unwrap(), dest_text, "{name}: 回退不得覆盖 target");
        }
    }

    #[test]
    fn yaml_pom_parent_chain_filtering_or_missing_pom_falls_back_to_maven() {
        // 嵌套中间父 POM 声明 filtering：必须沿 parent 链检查并回退。
        let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
        mock.add_file("pom.xml", "<project><modules><module>app</module></modules></project>");
        mock.add_file("app/pom.xml", "<project><parent><groupId>g</groupId><artifactId>mid</artifactId><relativePath>../mid/pom.xml</relativePath></parent></project>");
        mock.add_file("mid/pom.xml", "<project><build><resources><resource><filtering>true</filtering></resource></resources></build></project>");
        mock.add_file("app/src/main/resources/application.yaml", "a: ${spring.application.name}\n");
        mock.add_file("app/target/classes/application.yaml", "a: ${spring.application.name}\n");
        queue_resources("/project", &["/project/app/src/main/resources/application.yaml"]);
        let _ = manual(&p, &c);
        assert_eq!(mock.configuration_runs().len(), 1, "中间父 POM filtering 必须回退 Maven");
        assert_eq!(mock.configuration_runs()[0].1, "compile");

        // 必需的启动 POM 缺失：回退。
        let (mock, c, p) = resource_sync_mock("debug", "refresh-only");
        let mut missing = c.clone();
        missing.pom = "missing/pom.xml".into();
        save("/project", &missing).unwrap();
        mock.add_file("app/src/main/resources/application.yaml", "a: ${spring.application.name}\n");
        mock.add_file("app/target/classes/application.yaml", "a: ${spring.application.name}\n");
        queue_resources("/project", &["/project/app/src/main/resources/application.yaml"]);
        let _ = manual(&p, &missing);
        assert_eq!(mock.configuration_runs().len(), 1, "必需 POM 缺失必须回退 Maven");
        assert_eq!(mock.configuration_runs()[0].1, "compile");
    }

    #[test]
    fn running_status_shows_compact_timing_effective_total_and_never_masks_failure() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        let change_at = now().saturating_sub(2_000);
        let compile_at = now().saturating_sub(500);
        let state = State {
            enabled: true,
            app_running: Some("a-live".into()),
            last_compile_ok: Some(true),
            last_compile_ms: Some(1_200),
            last_change_at: Some(change_at),
            last_compile_at: Some(compile_at),
            change_seq: 1,
            ..Default::default()
        };
        persist("/project", &state).unwrap();
        // 旧回执（早于本次编译）不得显示已生效，只能显示编译耗时。
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine":"echo","mode":"reload","session":"agent-1","pid":"4321","state":"reloaded",
            "updated_at": compile_at.saturating_sub(100), "last_reload_at": compile_at.saturating_sub(100),
            "pending_failures":0,"pending_restart":false,"request_target":"agent-1","request_seq":1,
            "message":"Method bodies replaced successfully"
        }).to_string());
        let old_text = status_label("/project", &state);
        assert!(old_text.contains("运行中") && old_text.contains("编译完成 1.2s"), "{old_text}");
        assert!(!old_text.contains("已生效"), "旧回执不得误报已生效: {old_text}");

        // 匹配本次变更/编译时间的 reloaded 回执：显示运行中、编译耗时与总耗时。
        let receipt_at = now();
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine":"echo","mode":"reload","session":"agent-1","pid":"4321","state":"reloaded",
            "updated_at": receipt_at, "last_reload_at": receipt_at,
            "pending_failures":0,"pending_restart":false,"request_target":"agent-1","request_seq":1,
            "message":"Method bodies replaced successfully"
        }).to_string());
        let ok_text = status_label("/project", &state);
        assert!(ok_text.contains("运行中") && ok_text.contains("编译完成 1.2s"), "{ok_text}");
        assert!(ok_text.contains("已生效") && ok_text.contains("总耗时"), "{ok_text}");

        // 失败/部分失败回执不得显示已生效。
        for (state_name, failures, restart) in [("reload_failed", 0u64, false), ("reloaded", 1u64, false)] {
            mock.add_file(".echo-agent/status.json", &serde_json::json!({
                "engine":"echo","mode":"reload","session":"agent-1","pid":"4321","state":state_name,
                "updated_at": receipt_at, "last_reload_at": receipt_at,
                "pending_failures": failures, "pending_restart": restart,
                "request_target":"agent-1","request_seq":1,"message":"boom"
            }).to_string());
            let text = status_label("/project", &state);
            assert!(!text.contains("已生效"), "{state_name}: 失败回执不得显示已生效: {text}");
        }

        // YAML 待重启在运行中仍显示。
        let yaml_state = State {
            enabled: true,
            app_running: Some("a-live".into()),
            last_compile_ok: Some(true),
            last_compile_ms: Some(12),
            last_sync_only: true,
            last_sync_note: Some("待手动重启生效（服务未停止）".into()),
            change_seq: 2,
            ..Default::default()
        };
        let yaml_text = status_label("/project", &yaml_state);
        assert!(yaml_text.contains("运行中") && yaml_text.contains("同步完成 12ms") && yaml_text.contains("待重启"), "{yaml_text}");

        // 编译失败不被运行中遮盖。
        let failed_state = State {
            enabled: true,
            app_running: Some("a-live".into()),
            last_compile_ok: Some(false),
            ..Default::default()
        };
        let failed_text = status_label("/project", &failed_state);
        assert!(failed_text.contains("运行中") && failed_text.contains("编译失败"), "{failed_text}");
        assert!(!failed_text.contains("已生效"), "{failed_text}");
    }

    #[test]
    fn echo_maven_mapper_change_also_requests_refresh_and_never_stops() {
        let (mock, c, p) = resource_sync_mock("echo", "reload");
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"/>"#);
        let mut s = State {
            enabled: true,
            inflight_active: true,
            inflight_resources: BTreeSet::from(["/project/app/src/main/resources/mapper/X.xml".to_owned()]),
            abi_candidates: Vec::new(),
            ..Default::default()
        };
        s.change_seq = 4;
        let msg = handoff_or_restart(Some(&p), "/project", &c, &mut s, true).unwrap().message;
        assert!(msg.contains("已请求刷新 Mapper XML"), "{msg}");
        let request: serde_json::Value = serde_json::from_str(&p.read_file(".echo-agent/refresh-request.json").unwrap()).unwrap();
        assert_eq!(request["target"], "agent-s1");
        assert_eq!(request["kind"], "auto-mapper");
        assert!(mock.stopped_runs().is_empty());
    }

    #[test]
    fn structural_compile_change_skips_host_reload_and_never_stops_or_restarts_service() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        let c = debug_project_with_app(&mock);
        let old = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001)]);
        let new = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001), ("extra", "()V", 0x0001)]);
        let class_rel = "app/target/classes/demo/App.class";
        mock.add_file_bytes(class_rel, &new);
        let old_text = abi::class_abi(&old).unwrap().text;
        let app_id = host::start_run("app", &[], false).unwrap();
        persist(
            "/project",
            &State {
                enabled: true,
                running: Some("build".into()),
                app_running: Some(app_id.clone()),
                change_seq: 0,
                abi_before: BTreeMap::from([(class_rel.to_owned(), old_text)]),
                abi_candidates: vec![class_rel.to_owned()],
                ..Default::default()
            },
        )
        .unwrap();
        mock.on_command("debug.reloadChangedClasses", |_| Ok(None));
        events(&[compile_ok_event("build")], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.change_seq, 1);
        assert!(mock.stopped_runs().is_empty(), "结构变更不得停止旧服务");
        assert_eq!(mock.configuration_runs().len(), 1, "结构变更不得创建新 run");
        assert_eq!(s.app_running.as_deref(), Some(app_id.as_str()), "旧服务保持运行");
        assert!(mock.timers().is_empty(), "结构变更不能再尝试宿主热重定义");
        assert!(s.last_change.as_deref().unwrap_or("").contains("新增方法 extra()"), "{:?}", s.last_change);
        let ui = scoped_get("ui:", "/project").unwrap().unwrap_or_default();
        assert!(ui.contains("新增方法 extra()") && ui.contains("服务未停止"), "{ui}");
        let raw = scoped_get(AUTO_PREFIX, "/project").unwrap().unwrap();
        assert!(!raw.contains("restart_pending"), "{raw}");
        let _ = c;
    }

    #[test]
    fn structural_change_never_stops_repackages_or_restarts_service() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "maven-boot".into();
        c.pom = "app/pom.xml".into();
        save("/project", &c).unwrap();
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId><version>1.0</version></project>");
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        let old = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001)]);
        let new = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001), ("extra", "()V", 0x0001)]);
        let class_rel = "app/target/classes/demo/App.class";
        mock.add_file_bytes(class_rel, &new);
        let old_text = abi::class_abi(&old).unwrap().text;
        let app_id = host::start_run("app", &[], false).unwrap();
        persist(
            "/project",
            &State {
                enabled: true,
                running: Some("build".into()),
                app_running: Some(app_id.clone()),
                abi_before: BTreeMap::from([(class_rel.to_owned(), old_text)]),
                abi_candidates: vec![class_rel.to_owned()],
                ..Default::default()
            },
        )
        .unwrap();
        events(&[compile_ok_event("build")], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(mock.stopped_runs().is_empty(), "结构变更不得停止旧服务");
        assert!(s.app_running.as_deref() == Some(app_id.as_str()));
        assert!(s.package_running.is_none(), "结构变更不得自动重打或重启");
        assert!(!s.start_after_package);
        let runs: Vec<String> = mock.configuration_runs().into_iter().map(|r| r.1).collect();
        assert_eq!(runs, vec!["app"], "不得新增 package 或 app run：{runs:?}");
        let ui = scoped_get("ui:", "/project").unwrap().unwrap_or_default();
        assert!(ui.contains("新增方法 extra()") && ui.contains("未停止"), "{ui}");
    }

    #[test]
    fn echo_jbr_running_pure_java_structural_change_defers_to_agent_receipt() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        mock.add_project("/project");
        mock.set_setting("javaPath", "\"C:/jbr-17/bin/java.exe\"");
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        c.launch = "java".into();
        c.jvm_args.clear();
        save("/project", &c).unwrap();
        let old = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001)]);
        let new = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001), ("extra", "()V", 0x0001)]);
        let class_rel = "app/target/classes/demo/App.class";
        mock.add_file_bytes(class_rel, &new);
        let old_text = abi::class_abi(&old).unwrap().text;
        let p = mock.invocation().project().unwrap();
        let mut s = State {
            enabled: true,
            running: Some("build".into()),
            app_running: Some("a-live".into()),
            abi_before: BTreeMap::from([(class_rel.to_owned(), old_text)]),
            abi_candidates: vec![class_rel.to_owned()],
            ..Default::default()
        };
        let outcome = handoff_or_restart(Some(&p), "/project", &c, &mut s, true).unwrap();
        assert_eq!(outcome.kind, HandoffKind::AgentStructural);
        assert_eq!(outcome.message, "结构变更，以 Agent 回执为准");
        assert_eq!(s.last_change.as_deref(), Some("结构变更，以 Agent 回执为准"));
        for forbidden in ["跳过", "手动重启", "需重启", "已生效", "成功"] {
            assert!(!outcome.message.contains(forbidden), "{forbidden}: {}", outcome.message);
            assert!(!s.last_change.as_deref().unwrap_or("").contains(forbidden), "{forbidden}: {:?}", s.last_change);
        }
        assert!(mock.notifications().is_empty(), "不得通知重启或宣称结果：{:?}", mock.notifications());
        assert!(mock.timers().is_empty(), "Echo Agent 路径不触发宿主重定义定时器");
        assert!(mock.stopped_runs().is_empty());
        assert!(mock.configuration_runs().is_empty());
    }

    #[test]
    fn echo_structural_agent_path_requires_running_jbr_enhanced_pure_java_only() {
        for (label, engine, java, running, jvm_args, mixed_resource) in [
            ("debug", "debug", "C:/jbr-17/bin/java.exe", true, Vec::<String>::new(), false),
            ("plain-jdk", "echo", "C:/jdk-17/bin/java.exe", true, Vec::new(), false),
            ("not-running", "echo", "C:/jbr-17/bin/java.exe", false, Vec::new(), false),
            ("disabled-jvm-flag", "echo", "C:/jbr-17/bin/java.exe", true, vec!["-XX:-AllowEnhancedClassRedefinition".to_owned()], false),
            ("mixed-resource", "echo", "C:/jbr-17/bin/java.exe", true, Vec::new(), true),
        ] {
            let mock = MockHost::install().with_capabilities(&[
                "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java",
            ]);
            mock.add_project("/project");
            mock.set_setting("javaPath", &format!("\"{java}\""));
            let mut c = crate::tests::config();
            c.engine = engine.into();
            c.launch = "java".into();
            c.jvm_args = jvm_args;
            save("/project", &c).unwrap();
            let old = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001)]);
            let new = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001), ("extra", "()V", 0x0001)]);
            let class_rel = "app/target/classes/demo/App.class";
            mock.add_file_bytes(class_rel, &new);
            let old_text = abi::class_abi(&old).unwrap().text;
            let mut pending_resources = BTreeSet::new();
            if mixed_resource {
                mock.add_file("app/src/main/resources/application.yaml", "a: 1\n");
                pending_resources.insert("/project/app/src/main/resources/application.yaml".to_owned());
            }
            let p = mock.invocation().project().unwrap();
            let mut s = State {
                enabled: true,
                running: Some("build".into()),
                app_running: running.then(|| "a-live".to_owned()),
                pending_resources,
                abi_before: BTreeMap::from([(class_rel.to_owned(), old_text)]),
                abi_candidates: vec![class_rel.to_owned()],
                ..Default::default()
            };
            let outcome = handoff_or_restart(Some(&p), "/project", &c, &mut s, true).unwrap();
            assert_eq!(outcome.kind, HandoffKind::StructuralSkipped, "{label}");
            assert!(outcome.message.contains("已跳过热更新") && outcome.message.contains("请手动重启"), "{label}: {}", outcome.message);
            assert!(s.last_change.as_deref().unwrap_or("").contains("需重启"), "{label}: {:?}", s.last_change);
        }
    }

    #[test]
    fn echo_jbr_running_mapper_xml_keeps_mapper_refresh_path() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        mock.add_project("/project");
        mock.set_setting("javaPath", "\"C:/jbr-17/bin/java.exe\"");
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        c.launch = "java".into();
        c.jvm_args.clear();
        save("/project", &c).unwrap();
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"/>"#);
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine":"echo","mode":"reload","session":"agent-1","pid":"4321","state":"ready",
            "request_target":"","request_seq":0
        }).to_string());
        let p = mock.invocation().project().unwrap();
        let mut s = State {
            enabled: true,
            app_running: Some("a-live".into()),
            pending_resources: BTreeSet::from(["/project/app/src/main/resources/mapper/X.xml".to_owned()]),
            change_seq: 1,
            ..Default::default()
        };
        let outcome = handoff_or_restart(Some(&p), "/project", &c, &mut s, true).unwrap();
        assert_eq!(outcome.kind, HandoffKind::MapperRefresh);
        assert!(outcome.message.contains("Mapper XML"), "{}", outcome.message);
        assert!(s.last_change.as_deref().unwrap_or("").starts_with("Mapper XML"), "{:?}", s.last_change);
        assert!(mock.stopped_runs().is_empty());
    }

    #[test]
    fn host_redefinition_failure_keeps_service_and_prompts_retry() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        debug_project_with_app(&mock);
        let app_id = host::start_run("app", &[], false).unwrap();
        persist(
            "/project",
            &State { enabled: true, app_running: Some(app_id.clone()), change_seq: 1, ..Default::default() },
        )
        .unwrap();
        let message = reload_failed("/project", "obsolete method").unwrap().unwrap();
        assert!(message.contains("热更新失败") && message.contains("obsolete method") && message.contains("服务未停止"), "{message}");
        assert!(mock.stopped_runs().is_empty(), "热更新失败不得停止服务");
        assert_eq!(mock.configuration_runs().len(), 1, "热更新失败不得创建新 run");
        let s = read("/project").unwrap();
        assert_eq!(s.app_running.as_deref(), Some(app_id.as_str()), "旧服务保持运行");
        assert!(ui_message_banner("/project").contains("obsolete method"));
        // 再次收到失败仍只提示，不停止也不新建 run。
        assert!(reload_failed("/project", "obsolete method").unwrap().is_some());
        assert!(mock.stopped_runs().is_empty());
        assert_eq!(mock.configuration_runs().len(), 1);
    }

    #[test]
    fn agent_status_restart_required_only_prompts_and_keeps_service() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:java",
        ]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() }]);
        let app_id = host::start_run("app", &[], false).unwrap();
        persist("/project", &State { enabled: true, app_running: Some(app_id.clone()), ..Default::default() }).unwrap();
        let status = serde_json::json!({
            "engine": "echo", "mode": "reload", "state": "restart_required", "pending_restart": true,
            "updated_at": 1700000000000u64, "message": "Restart required: structural change"
        });
        mock.add_file(".echo-agent/status.json", &status.to_string());
        let changed = Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec![], modified: vec!["/project/.echo-agent/status.json".into()], removed: vec![],
            ..Default::default()
        });
        events(&[changed.clone()], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(mock.stopped_runs().is_empty(), "Agent 报告结构变更不得停止服务");
        assert_eq!(mock.configuration_runs().len(), 1, "Agent 报告结构变更不得创建新 run");
        assert_eq!(s.app_running.as_deref(), Some(app_id.as_str()));
        let ui = ui_message_banner("/project");
        assert!(ui.contains("Restart required") && ui.contains("服务未停止"), "{ui}");
        let notes = mock.notifications().len();
        assert!(mock.notifications().iter().any(|n| n.title == "需要重启服务" && n.body.contains("服务未停止")), "{:?}", mock.notifications());
        // 同一 updated_at 重复事件不能重复提示。
        events(&[changed], &mock.invocation());
        assert_eq!(mock.notifications().len(), notes);
        assert!(mock.stopped_runs().is_empty());
        assert_eq!(mock.configuration_runs().len(), 1);
    }

    #[test]
    fn refresh_only_agent_status_never_auto_restarts_for_old_pending_complex_xml_or_failure() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "process:java",
        ]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() }]);
        let app_id = host::start_run("app", &[], false).unwrap();
        persist("/project", &State { enabled: true, app_running: Some(app_id.clone()), ..Default::default() }).unwrap();
        let statuses = [
            // 旧版 refresh-only Agent 残留 pending_restart：没有回执字段，也不能触发自动停服。
            serde_json::json!({
                "engine": "echo", "mode": "refresh-only", "state": "restart_required", "pending_restart": true,
                "updated_at": 1700000001000u64, "class": "spring",
                "message": "MyBatis XML: 0 reloaded, 0 failed, 17 restart required (jar mapper)"
            }),
            // 手动刷新回执：17 份 jar 内 XML 旧 Agent 误报 restart_required。
            serde_json::json!({
                "engine": "echo", "mode": "refresh-only", "state": "restart_required", "pending_restart": true,
                "request_target": "agent-1", "request_seq": 5, "updated_at": 1700000002000u64, "class": "spring",
                "message": "MyBatis XML: 0 reloaded, 0 failed, 17 restart required"
            }),
            // 显式修改复杂/不可热更 XML：只提示手动重启，不自动停服。
            serde_json::json!({
                "engine": "echo", "mode": "refresh-only", "state": "restart_required", "pending_restart": true,
                "request_target": "agent-1", "request_seq": 6, "updated_at": 1700000003000u64, "class": "spring",
                "message": "MyBatis XML: 0 reloaded, 0 failed, 1 restart required (unsupported complex mapper feature <cache>)"
            }),
            // 手动刷新失败残留 pending_restart 同样不自动停服。
            serde_json::json!({
                "engine": "echo", "mode": "refresh-only", "state": "refresh_failed", "pending_restart": true,
                "request_target": "agent-1", "request_seq": 7, "updated_at": 1700000004000u64, "class": "spring",
                "message": "Spring refresh failed: boom"
            }),
        ];
        let p = mock.invocation().project().unwrap();
        for status in &statuses {
            p.write_file(".echo-agent/status.json", &status.to_string()).unwrap();
            let changed = Event::FilesChanged(openidea_plugin::FilesChanged {
                created: vec![], modified: vec!["/project/.echo-agent/status.json".into()], removed: vec![],
                ..Default::default()
            });
            events(&[changed], &mock.invocation());
            let s = read("/project").unwrap();
            assert!(mock.stopped_runs().is_empty(), "refresh-only 状态不得 stop_run: {status}");
            assert_eq!(s.app_running.as_deref(), Some(app_id.as_str()));
        }
        // 真正 Java 结构变更（reload 模式 Agent 报告 restart_required）也只提示、不停止不重启。
        let reload_status = serde_json::json!({
            "engine": "echo", "mode": "reload", "state": "restart_required", "pending_restart": true,
            "updated_at": 1700000005000u64, "class": "demo.App",
            "message": "Restart required: structural change"
        });
        p.write_file(".echo-agent/status.json", &reload_status.to_string()).unwrap();
        let changed = Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec![], modified: vec!["/project/.echo-agent/status.json".into()], removed: vec![],
            ..Default::default()
        });
        events(&[changed], &mock.invocation());
        assert!(mock.stopped_runs().is_empty());
        assert_eq!(mock.configuration_runs().len(), 1);
        assert_eq!(read("/project").unwrap().app_running.as_deref(), Some(app_id.as_str()));
        let ui = ui_message_banner("/project");
        assert!(ui.contains("Restart required") && ui.contains("服务未停止"), "{ui}");
    }

    #[test]
    fn running_stale_jar_is_reported_on_app_start_context() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "app/pom.xml".into();
        c.java_args = vec!["-jar".into(), "app/target/app.jar".into()];
        save("/project", &c).unwrap();
        mock.add_file("app/target/app.jar", "jar");
        let p = mock.invocation().project().unwrap();
        let mut s = State { enabled: true, jar_stale: true, ..Default::default() };
        let note = check_running_stale_jar(Some(&p), "/project", &c, &mut s).unwrap();
        assert!(note.contains("旧 JAR") && note.contains("app/target/app.jar"), "{note}");
        let mut fresh = State { enabled: true, ..Default::default() };
        assert!(check_running_stale_jar(Some(&p), "/project", &c, &mut fresh).is_none());
    }

    #[test]
    fn java_classes_redefined_error_event_only_prompts_without_restart() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        debug_project_with_app(&mock);
        let app_id = host::start_run("app", &[], false).unwrap();
        persist(
            "/project",
            &State { enabled: true, app_running: Some(app_id.clone()), change_seq: 1, ..Default::default() },
        )
        .unwrap();
        let event = Event::Other {
            kind: "java-classes-redefined".into(),
            data: serde_json::json!({
                "session": "dbg-x", "config": "app", "classes": ["com.a.Foo"], "error": "obsolete method"
            })
            .to_string(),
        };
        let invocation = mock.invocation();
        crate::redefined::events(&[event], &invocation);
        assert!(mock.stopped_runs().is_empty(), "宿主重定义错误不得停止服务");
        assert_eq!(mock.configuration_runs().len(), 1, "宿主重定义错误不得创建新 run");
        let s = read("/project").unwrap();
        assert_eq!(s.app_running.as_deref(), Some(app_id.as_str()));
        assert!(
            mock.notifications().iter().any(|n| n.title == "类重定义失败" && n.body.contains("obsolete method") && n.body.contains("服务未停止")),
            "{:?}",
            mock.notifications()
        );
        assert!(ui_message_banner("/project").contains("obsolete method"));
    }

    #[test]
    fn legacy_restart_pending_is_ignored_and_cleaned_on_next_persist() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        let raw = serde_json::json!({
            "enabled": true,
            "app_running": "a1",
            "restart_pending": "旧版本自动重启",
            "restarted_seq": 1,
            "await_restart_confirm": true
        }).to_string();
        host::storage::set(&scoped_key(AUTO_PREFIX, "/project"), &raw).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.app_running.as_deref(), Some("a1"));
        persist("/project", &s).unwrap();
        let cleaned = host::storage::get(&scoped_key(AUTO_PREFIX, "/project")).unwrap().unwrap();
        assert!(!cleaned.contains("restart_pending") && !cleaned.contains("restarted_seq") && !cleaned.contains("await_restart_confirm"), "{cleaned}");
        assert!(mock.stopped_runs().is_empty());
    }

    #[test]
    fn manual_compile_is_immediate_and_does_not_wait_for_debounce_timer() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        persist("/project", &State { enabled: true, dirty_at: Some(now()), ..Default::default() }).unwrap();
        let p = mock.invocation().project().unwrap();
        let message = manual(&p, &c).unwrap().unwrap();
        assert!(message.contains("已受理") || message.contains("正在编译") || message.contains("编译完成"), "{message}");
        assert_eq!(mock.configuration_runs().len(), 1, "手动编译必须立即启动，不等待 1200ms 防抖");
        assert!(!mock.timers().contains_key(&debounce_timer_id("/project")));
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && s.dirty_at.is_none());
    }

    #[test]
    fn edits_during_maven_compile_are_preserved_and_recompile_once() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 1; }");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        let p = mock.invocation().project().unwrap();
        assert!(manual(&p, &c).unwrap().is_some());
        let started = read("/project").unwrap();
        assert!(started.running.is_some() && started.inflight_active);
        let first_id = started.running.clone().unwrap();

        // 编译进行中修改并保存：新改动进入 pending，不能被本次编译成功后的清理吞掉。
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 2; }");
        events(&[Event::FileSaved("/project/app/src/main/java/demo/App.java".into())], &mock.invocation());
        let mid = read("/project").unwrap();
        assert!(mid.pending.iter().any(|p| p.ends_with("App.java")), "编译中改动必须保留在 pending");
        assert!(mid.dirty_at.is_some());
        assert_eq!(mock.configuration_runs().len(), 1, "编译中不能并发启动第二次编译");

        let done = Event::Other {
            kind: "run-exited".into(),
            data: serde_json::json!({"id":first_id,"config":"compile","status":0,"killed":false}).to_string(),
        };
        events(&[done], &mock.invocation());
        let after = read("/project").unwrap();
        assert!(after.pending.iter().any(|p| p.ends_with("App.java")), "编译成功不能丢失编译中改动");
        assert!(after.dirty_at.is_some());
        assert!(!after.inflight_active);
        assert_eq!(mock.configuration_runs().len(), 1);
        assert!(mock.timers().contains_key(&debounce_timer_id("/project")));
        // 模拟定时器在末次变更满 1200ms 后触发。
        let mut due_state = read("/project").unwrap();
        due_state.dirty_at = Some(now().saturating_sub(IDLE_MS));
        persist("/project", &due_state).unwrap();
        let timer = mock.fire_timer(&debounce_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        assert_eq!(mock.configuration_runs().len(), 2, "编译中改动应在空闲后合并为一次后续编译");
    }

    #[test]
    fn failed_maven_compile_restores_inflight_pending_for_retry() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        let changed = "/project/app/src/main/java/demo/App.java".to_owned();
        persist("/project", &State {
            enabled: true,
            running: Some("bad".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([changed.clone()]),
            ..Default::default()
        }).unwrap();
        let event = Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"bad","config":"compile","status":1,"killed":false}"#.into(),
        };
        events(&[event], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.pending.contains(&changed), "编译失败必须恢复在途待编译文件以便手动重试");
        assert!(!s.inflight_active);
        assert_eq!(s.last_compile_ok, Some(false));
    }

    #[test]
    fn debug_mapper_xml_routes_to_manual_refresh_without_auto_restart() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        debug_project_with_app(&mock);
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"/>"#);
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine":"echo","mode":"refresh-only","session":"agent-1","pid":"1234","state":"ready",
            "request_target":"","request_seq":0
        }).to_string());
        let app_id = host::start_run("app", &[], false).unwrap();
        let resource = "/project/app/src/main/resources/mapper/X.xml".to_owned();
        persist("/project", &State {
            enabled: true,
            running: Some("build".into()),
            app_running: Some(app_id.clone()),
            inflight_active: true,
            inflight_resources: BTreeSet::from([resource]),
            ..Default::default()
        }).unwrap();
        events(&[compile_ok_event("build")], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(mock.stopped_runs().is_empty(), "support Mapper XML 不应自动停服");
        assert!(mock.timers().is_empty(), "Mapper XML 不走宿主类重定义定时器");
        assert!(s.last_change.as_deref().unwrap_or("").contains("Mapper XML") && s.last_change.as_deref().unwrap_or("").contains("已请求刷新"), "{:?}", s.last_change);
        // 自动发送的请求只复用 target+seq 协议；发送不等于生效，未收到同 target+seq 回执前状态仍为等待。
        let ui = scoped_get("ui:", "/project").unwrap().unwrap_or_default();
        assert!(ui.contains("已请求刷新 Mapper XML，等待回执") && !ui.contains("不视为已生效"), "{ui}");
        let p = mock.invocation().project().unwrap();
        let raw = p.read_file(".echo-agent/refresh-request.json").unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(value["target"], "agent-1");
        assert_eq!(value["kind"], "auto-mapper");
        let seq = value["seq"].as_u64().unwrap();
        assert!(seq > 0);
        let note = crate::redefined::refresh_note("/project");
        assert!(note.contains("[等待]") && note.contains("等待 Mapper XML 刷新回执"), "{note}");
        assert!(!note.contains("agent-1") && !note.contains(&seq.to_string()), "{note}");
        assert!(mock.notifications().iter().all(|n| n.level != NotificationLevel::Info), "自动请求发送成功不弹成功通知");
    }

    #[test]
    fn debug_mapper_xml_with_stale_refresh_pending_routes_to_manual_refresh_without_auto_restart() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        debug_project_with_app(&mock);
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"/>"#);
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine":"echo","mode":"refresh-only","session":"agent-old","pid":"1234","state":"restart_required",
            "pending_failures":1,"pending_restart":true,"class":"spring","request_target":"","request_seq":0,
            "message":"MyBatis XML: 0 reloaded, 0 failed, 17 restart required (jar mapper)"
        }).to_string());
        let app_id = host::start_run("app", &[], false).unwrap();
        let resource = "/project/app/src/main/resources/mapper/X.xml".to_owned();
        persist("/project", &State {
            enabled: true,
            running: Some("build".into()),
            app_running: Some(app_id.clone()),
            inflight_active: true,
            inflight_resources: BTreeSet::from([resource]),
            ..Default::default()
        }).unwrap();
        events(&[compile_ok_event("build")], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(mock.stopped_runs().is_empty(), "旧 refresh-only pending_restart 不应让 XML 修改自动停服");
        assert!(s.last_change.as_deref().unwrap_or("").contains("Mapper XML"), "{:?}", s.last_change);
        let p = mock.invocation().project().unwrap();
        let value: serde_json::Value = serde_json::from_str(&p.read_file(".echo-agent/refresh-request.json").unwrap()).unwrap();
        assert_eq!(value["target"], "agent-old");
        assert_eq!(value["kind"], "auto-mapper");
    }

    #[test]
    fn mapper_xml_with_java_method_body_change_requests_refresh_and_keeps_host_handoff() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        debug_project_with_app(&mock);
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"/>"#);
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine":"echo","mode":"refresh-only","session":"agent-1","pid":"1234","state":"ready",
            "request_target":"","request_seq":0
        }).to_string());
        let old = abi::test_class("demo/App", &[], &[("run", "()V", 0x0001)]);
        let class_rel = "app/target/classes/demo/App.class";
        mock.add_file_bytes(class_rel, &old);
        let old_text = abi::class_abi(&old).unwrap().text;
        let app_id = host::start_run("app", &[], false).unwrap();
        persist("/project", &State {
            enabled: true,
            running: Some("build".into()),
            app_running: Some(app_id.clone()),
            inflight_active: true,
            inflight_resources: BTreeSet::from(["/project/app/src/main/resources/mapper/X.xml".to_owned()]),
            abi_before: BTreeMap::from([(class_rel.to_owned(), old_text)]),
            abi_candidates: vec![class_rel.to_owned()],
            ..Default::default()
        }).unwrap();
        let reloads = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let reloads2 = reloads.clone();
        mock.on_command("debug.reloadChangedClasses", move |_| { reloads2.set(reloads2.get() + 1); Ok(None) });
        events(&[compile_ok_event("build")], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(mock.stopped_runs().is_empty(), "Mapper 场景不得自动停服");
        assert!(s.reload_pending, "与 Java 方法体混改时必须保留宿主重定义交接");
        assert!(mock.timers().contains_key(&reload_timer_id("/project")));
        let p = mock.invocation().project().unwrap();
        let value: serde_json::Value = serde_json::from_str(&p.read_file(".echo-agent/refresh-request.json").unwrap()).unwrap();
        assert_eq!(value["target"], "agent-1");
        assert_eq!(value["kind"], "auto-mapper");
        let timer = mock.fire_timer(&reload_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        assert_eq!(reloads.get(), 1, "宿主交接仍应调用 debug.reloadChangedClasses");
    }

    #[test]
    fn mapper_xml_without_agent_or_legacy_agent_skips_auto_restart_and_hints_manual_retry() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        debug_project_with_app(&mock);
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"/>"#);
        let app_id = host::start_run("app", &[], false).unwrap();
        let resource = "/project/app/src/main/resources/mapper/X.xml".to_owned();
        for legacy in [false, true] {
            if legacy {
                mock.add_file(".echo-agent/status.json", &serde_json::json!({
                    "engine":"echo","mode":"refresh-only","session":"legacy-agent","pid":"1234","state":"ready"
                }).to_string());
            } else {
                mock.add_file(".echo-agent/status.json", &serde_json::json!({
                    "engine":"echo","mode":"reload","state":"stopped","session":"old"
                }).to_string());
            }
            persist("/project", &State {
                enabled: true,
                running: Some("build".into()),
                app_running: Some(app_id.clone()),
                inflight_active: true,
                inflight_resources: BTreeSet::from([resource.clone()]),
                ..Default::default()
            }).unwrap();
            events(&[compile_ok_event("build")], &mock.invocation());
            assert!(mock.stopped_runs().is_empty(), "无 Agent/旧协议 Mapper 场景不得自动停服");
            assert!(mock.timers().is_empty(), "不得交接宿主类重定义或自动重启");
            let p = mock.invocation().project().unwrap();
            assert!(!p.exists(".echo-agent/refresh-request.json").unwrap(), "无 Agent/旧协议不得发送请求");
            let ui = scoped_get("ui:", "/project").unwrap().unwrap_or_default();
            assert!(ui.contains("未自动刷新 Mapper XML") && ui.contains("手动重试"), "{ui}");
            if legacy {
                assert!(ui.contains("Agent 版本过旧") && ui.contains("使用内置 Agent"), "{ui}");
            } else {
                assert!(ui.contains("无 Agent"), "{ui}");
            }
        }
    }

    #[test]
    fn event_debounce_document_800_save_fast_batch_1200_and_same_content_advances_without_duplicate() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands"]);
        mock.add_project("/project");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 1; }");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        let doc = Event::DocumentChanged(openidea_plugin::DocumentChanged {
            path: "/project/app/src/main/java/demo/App.java".into(), ..Default::default()
        });
        events(&[doc], &mock.invocation());
        let first = read("/project").unwrap();
        assert_eq!(first.dirty_delay_ms, Some(800), "DocumentChanged 防抖 800ms");
        assert_eq!(first.pending.len(), 1);
        assert_host_debounce_delay(&mock, "/project", first.dirty_at.unwrap(), DOCUMENT_IDLE_MS);

        // 同内容保存已入队：只把截止时间提前到保存加速档，不重复入队或增加指纹项。
        let dirty_at = first.dirty_at;
        let old_deadline = dirty_at.unwrap() + DOCUMENT_IDLE_MS;
        std::thread::sleep(std::time::Duration::from_millis(5));
        events(&[Event::FileSaved("/project/app/src/main/java/demo/App.java".into())], &mock.invocation());
        let saved = read("/project").unwrap();
        assert!(saved.dirty_at > dirty_at, "同内容保存应提前截止时间");
        assert!(saved.dirty_at.unwrap() + SAVE_FAST_MS < old_deadline, "同内容保存后的截止时间必须比文档防抖更早");
        assert_eq!(saved.dirty_delay_ms, Some(100), "FileSaved 目标防抖 100ms");
        assert_eq!(saved.pending.len(), 1, "同内容保存不能重复入队");
        assert_eq!(saved.fingerprints.len(), 1);
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250), "宿主定时器下限 250ms");
        let saved_dirty_at = saved.dirty_at;
        let saved_timer_due = saved.timer_due_at;
        std::thread::sleep(std::time::Duration::from_millis(5));
        events(&[Event::FileSaved("/project/app/src/main/java/demo/App.java".into())], &mock.invocation());
        let repeated = read("/project").unwrap();
        assert_eq!(repeated.dirty_at, saved_dirty_at, "重复同内容保存不得推迟截止时间");
        assert_eq!(repeated.dirty_delay_ms, Some(SAVE_FAST_MS));
        assert_eq!(repeated.timer_due_at, saved_timer_due, "不得重复重置已排定保存定时器");
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));

        // 新内容保存仍走保存加速档。
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 2; }");
        events(&[Event::FileSaved("/project/app/src/main/java/demo/App.java".into())], &mock.invocation());
        let changed = read("/project").unwrap();
        assert_eq!(changed.dirty_delay_ms, Some(100));
        assert_eq!(changed.pending.len(), 1);
        assert_eq!(mock.timers().get(&debounce_timer_id("/project")).copied(), Some(250));

        // FilesChanged 批量事件仍保持 1200ms。
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; class Other {}");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 3; }");
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec!["/project/app/src/main/java/demo/Other.java".into()],
            modified: vec!["/project/app/src/main/java/demo/App.java".into()],
            ..Default::default()
        })], &mock.invocation());
        let batch = read("/project").unwrap();
        assert_eq!(batch.dirty_delay_ms, Some(IDLE_MS), "批量事件仍为 1200ms");
        assert_eq!(batch.pending.len(), 2);
        assert_host_debounce_delay(&mock, "/project", batch.dirty_at.unwrap(), IDLE_MS);
    }

    #[test]
    fn files_changed_single_file_200ms_batch_1200_and_cross_event_different_files_do_not_storm() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands"]);
        mock.add_project("/project");
        mock.add_file("app/src/main/java/demo/A.java", "package demo; class A { int v = 1; }");
        mock.add_file("app/src/main/java/demo/B.java", "package demo; class B { int v = 1; }");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        // 单个不同文件 FilesChanged：200ms（低于宿主 250ms 下限，避免二次等待）。
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec!["/project/app/src/main/java/demo/A.java".into()], ..Default::default()
        })], &mock.invocation());
        let one = read("/project").unwrap();
        assert_eq!(FILES_CHANGED_SINGLE_MS, 200);
        assert_eq!(one.dirty_delay_ms, Some(FILES_CHANGED_SINGLE_MS), "单文件 FilesChanged 200ms");
        let delay = mock.timers().get(&debounce_timer_id("/project")).copied().unwrap();
        assert_eq!(delay, 250, "200ms 目标受宿主 250ms 下限约束，触发时已到截止时间");
        // 同文件再次变化保持单文件档，不重复入队。
        mock.add_file("app/src/main/java/demo/A.java", "package demo; class A { int v = 2; }");
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            modified: vec!["/project/app/src/main/java/demo/A.java".into()], ..Default::default()
        })], &mock.invocation());
        let same = read("/project").unwrap();
        assert_eq!(same.dirty_delay_ms, Some(FILES_CHANGED_SINGLE_MS));
        assert_eq!(same.pending.len(), 1);
        // 跨事件连续不同文件：升级批量 1200ms 合并，不拆成编译风暴。
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec!["/project/app/src/main/java/demo/B.java".into()], ..Default::default()
        })], &mock.invocation());
        let cross = read("/project").unwrap();
        assert_eq!(cross.dirty_delay_ms, Some(IDLE_MS), "跨事件不同文件必须合并为批量 1200ms");
        assert_eq!(cross.pending.len(), 2);
        assert_host_debounce_delay(&mock, "/project", cross.dirty_at.unwrap(), IDLE_MS);
        // 同一事件内 created+modified 去重后仅一个不同文件，仍为 300ms；两个不同文件为批量 1200ms。
        persist("/project", &State { enabled: true, ..Default::default() }).unwrap();
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec!["/project/app/src/main/java/demo/B.java".into()],
            modified: vec!["/project/app/src/main/java/demo/B.java".into()],
            ..Default::default()
        })], &mock.invocation());
        let dedup = read("/project").unwrap();
        assert_eq!(dedup.dirty_delay_ms, Some(FILES_CHANGED_SINGLE_MS), "同事件同路径去重后按单文件");
        assert_eq!(dedup.pending.len(), 1);
        persist("/project", &State { enabled: true, ..Default::default() }).unwrap();
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec!["/project/app/src/main/java/demo/A.java".into()],
            modified: vec!["/project/app/src/main/java/demo/B.java".into()],
            ..Default::default()
        })], &mock.invocation());
        let batch = read("/project").unwrap();
        assert_eq!(batch.dirty_delay_ms, Some(IDLE_MS), "多个不同文件保持批量 1200ms");
        assert_eq!(batch.pending.len(), 2);
    }

    #[test]
    fn files_changed_counts_only_changed_relevant_unique_files() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "editor.read", "ide.commands"]);
        mock.add_project("/project");
        let source = "/project/app/src/main/java/demo/A.java";
        mock.add_file("app/src/main/java/demo/A.java", "package demo; class A { int v = 1; }");
        mock.add_file("app/src/main/java/demo/B.java", "package demo; class B { int v = 1; }");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        // 一个真实相关变更 + 多个无关/生成物/重复路径：只按单文件 200ms，不升级批量。
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec![
                source.into(),
                source.replace('/', "\\"),
                "/project/app/target/classes/demo/A.class".into(),
                "/project/other/src/main/java/Other.java".into(),
                "/project/app/src/main/resources/rebel.xml".into(),
            ],
            modified: vec![source.into(), "/project/.echo-agent/status.json".into()],
            removed: vec!["/project/app/target/classes/demo/Old.class".into()],
            ..Default::default()
        })], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.dirty_delay_ms, Some(FILES_CHANGED_SINGLE_MS), "无关/重复路径不得抬高真实单文件档位");
        assert_eq!(s.pending.len(), 1);
        assert!(s.pending.iter().all(|p| p.ends_with("A.java")), "{:?}", s.pending);
        assert_eq!(s.fingerprints.len(), 1, "无关路径不读取指纹");
        let delay = mock.timers().get(&debounce_timer_id("/project")).copied().unwrap();
        assert_eq!(delay, 250);

        // 同内容回声（A 未变化）不参与多文件计数：同事件 B 真实变化仍走单文件 200ms。
        persist("/project", &State {
            enabled: true,
            fingerprints: s.fingerprints.clone(),
            ..Default::default()
        }).unwrap();
        mock.add_file("app/src/main/java/demo/B.java", "package demo; class B { int v = 2; }");
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            modified: vec![source.into(), "/project/app/src/main/java/demo/B.java".into()],
            ..Default::default()
        })], &mock.invocation());
        let single = read("/project").unwrap();
        assert_eq!(single.dirty_delay_ms, Some(FILES_CHANGED_SINGLE_MS), "同内容路径不得计为第二个变更文件");
        assert_eq!(single.pending.len(), 1);
        assert!(single.pending.iter().any(|p| p.ends_with("B.java")), "{:?}", single.pending);

        // 两个真实相关且内容变化的唯一文件才合并为 1200ms 批量。
        persist("/project", &State { enabled: true, ..Default::default() }).unwrap();
        mock.add_file("app/src/main/java/demo/A.java", "package demo; class A { int v = 2; }");
        mock.add_file("app/src/main/java/demo/B.java", "package demo; class B { int v = 3; }");
        events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
            modified: vec![source.into(), "/project/app/src/main/java/demo/B.java".into()],
            ..Default::default()
        })], &mock.invocation());
        let batch = read("/project").unwrap();
        assert_eq!(batch.dirty_delay_ms, Some(IDLE_MS), "两个真实变更文件仍合并为批量 1200ms");
        assert_eq!(batch.pending.len(), 2);
    }

    #[test]
    fn timing_records_handoff_to_redefined_event_without_content() {
        let _mock = MockHost::install().with_capabilities(&["storage"]);
        let handoff = now().saturating_sub(42);
        persist("/project", &State { enabled: true, last_handoff_at: Some(handoff), ..Default::default() }).unwrap();
        record_redefined_event("/project");
        let s = read("/project").unwrap();
        let elapsed = s.last_handoff_to_redefined_ms.unwrap();
        assert!(elapsed >= 42, "{elapsed}");
        let text = timing_text("/project");
        assert!(text.contains("交接到重定义事件") && text.contains("ms"), "{text}");
    }
    fn explode_cache_ready(mock: &MockHost, root: &str, c: &Config, main_class: &str, deps: &str) {
        let p = mock.invocation().project().unwrap();
        mock.add_file(if root.is_empty() { ".echo-agent/deps.cp" } else { ".echo-agent/deps.cp" }, deps);
        let key = exploded::fingerprint(&p, root, c);
        exploded::write_meta(&p, &exploded::Meta { key, main_class: main_class.into() }).unwrap();
    }

    fn debug_multimodule_mock() -> (MockHost, Config) {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "events", "process:mvn", "process:java",
        ]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><modules><module>app</module><module>common</module><module>unrelated</module></modules></project>");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId><dependency><artifactId>common</artifactId></dependency></project>");
        mock.add_file("common/pom.xml", "<project><artifactId>common</artifactId><version>1.0</version></project>");
        mock.add_file("unrelated/pom.xml", "<project><artifactId>unrelated</artifactId><version>1.0</version></project>");
        mock.add_file("app/src/main/java/demo/DemoApplication.java", "package demo; @SpringBootApplication public class DemoApplication { public static void main(String[] a){} }");
        mock.add_dir("app/target/classes");
        mock.add_file("app/target/classes/demo/DemoApplication.class", "cafe");
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "maven-boot".into();
        c.pom = "app/pom.xml".into();
        c.jvm_args.clear();
        c.compile_args = vec!["-pl".into(), "app".into(), "-am".into(), "-Pdev".into(), "-DskipTests".into(), "compile".into()];
        let mut common = c.modules[0].clone();
        common.path = "common".into();
        c.modules.push(common);
        let mut unrelated = c.modules[0].clone();
        unrelated.path = "unrelated".into();
        c.modules.push(unrelated);
        save("/project", &c).unwrap();
        set_debug_run_configurations(&mock, vec![
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
            PluginRunConfiguration { id: "deps".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "javac".into(), program: "java".into(), ..Default::default() },
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
        ]);
        (mock, c)
    }

    #[test]
    fn cold_run_backgrounds_deps_merges_clicks_and_starts_app_once() {
        let (mock, mut c) = debug_multimodule_mock();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        let p = mock.invocation().project().unwrap();
        let started = std::time::Instant::now();
        let msg = run_service(&p, "/project", &c).unwrap().unwrap();
        eprintln!("METRIC cold_click_feedback_ms={}", started.elapsed().as_millis());
        assert!(started.elapsed().as_millis() < 200, "冷启动点击反馈应 <200ms: {:?}", started.elapsed());
        assert!(msg.contains("后台生成") || msg.contains("运行时依赖"), "{msg}");
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, "deps");
        let args = &runs[0].2;
        for expected in ["-pl", "app", "-am", "compile", "dependency:build-classpath", "-Dmdep.outputFile=target/echo-deps.cp", "-DincludeScope=runtime", "-Pdev"] {
            assert!(args.iter().any(|a| a == expected), "missing {expected}: {args:?}");
        }
        let s = read("/project").unwrap();
        assert!(s.deps_running.is_some() && s.deps_start_after && s.app_running.is_none());
        // 重复点击按项目合并，不重复启动依赖任务。
        let again = run_service(&p, "/project", &c).unwrap().unwrap();
        assert!(again.contains("合并"), "{again}");
        assert_eq!(mock.configuration_runs().len(), 1);
        // 依赖任务完成：校验启动模块输出并只继续启动一次 app。
        mock.add_file("app/target/echo-deps.cp", "/project/common/target/classes\n");
        let done_id = runs[0].0.clone();
        let started_ev = Event::Other { kind: "run-started".into(), data: serde_json::json!({"id":done_id,"config":"deps","debug":false}).to_string() };
        events(&[started_ev], &mock.invocation());
        let done = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":done_id,"config":"deps","status":0,"killed":false}).to_string() };
        events(&[done.clone()], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["deps", "app"]);
        let s = read("/project").unwrap();
        assert!(s.deps_running.is_none() && !s.deps_start_after && s.pending_run.is_some(), "state={:?} runs={:?} banner={}", s.deps_running, mock.configuration_runs(), ui_message_banner("/project"));
        assert!(!runs[0].3, "deps 辅助命令不调试");
        assert!(!runs[1].3, "echo 引擎依赖就绪后普通启动 app（无调试器）");
        let argfile = p.read_file(exploded::ARGFILE).unwrap();
        assert!(argfile.contains("/project/app/target/classes"), "{argfile}");
        assert!(argfile.contains("/project/common/target/classes"), "{argfile}");
        assert!(argfile.contains("\ndemo.DemoApplication\n"), "{argfile}");
        assert!(!argfile.contains("unrelated"), "无关模块不能进入启动 classpath: {argfile}");
        assert!(!argfile.contains("common-1.0.jar"), "本地模块 classes 必须替换匹配 artifact: {argfile}");
        // 重复完成事件不能再次启动 app。
        events(&[done], &mock.invocation());
        assert_eq!(mock.configuration_runs().len(), 2);
    }

    #[test]
    fn deps_failure_clears_busy_allows_retry_and_discards_stale_result() {
        let (mock, mut c) = debug_multimodule_mock();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        let p = mock.invocation().project().unwrap();
        assert!(run_service(&p, "/project", &c).unwrap().unwrap().contains("后台生成"));
        let first = mock.configuration_runs()[0].0.clone();
        let failed = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":first,"config":"deps","status":1,"killed":false}).to_string() };
        events(&[failed], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.deps_running.is_none() && !s.deps_start_after, "失败必须清除忙态");
        assert_eq!(s.last_run_ok, Some(false));
        assert!(p.read_file(exploded::META_FILE).is_err(), "失败不能写缓存元信息");
        assert!(ui_message_banner("/project").contains("可重试") && ui_message_banner("/project").contains("显式 JAR"), "{}", ui_message_banner("/project"));
        // 可重试。
        let retry = run_service(&p, "/project", &c).unwrap().unwrap();
        assert!(retry.contains("后台生成") || retry.contains("运行时依赖"), "{retry}");
        assert_eq!(mock.configuration_runs().len(), 2);
        // 任务运行期间配置变化：完成结果必须丢弃，不能写 meta 或启动 app。
        let second_id = mock.configuration_runs()[1].0.clone();
        let mut changed = c.clone();
        changed.profile_mode = Some("manual".into());
        changed.profile = "prod".into();
        save("/project", &changed).unwrap();
        mock.add_file("app/target/echo-deps.cp", "/project/common/target/classes\n");
        let stale_done = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":second_id,"config":"deps","status":0,"killed":false}).to_string() };
        events(&[stale_done], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.deps_running.is_none() && s.pending_run.is_none() && s.app_running.is_none());
        assert!(p.read_file(exploded::META_FILE).is_err(), "过期任务结果不能写入缓存");
        assert!(ui_message_banner("/project").contains("过期") || ui_message_banner("/project").contains("已变化"), "{}", ui_message_banner("/project"));
        assert_eq!(mock.configuration_runs().iter().filter(|r| r.1 == "app").count(), 0);
    }

    #[test]
    fn warm_run_uses_exploded_cache_without_package_and_keeps_external_jar() {
        let (mock, mut c) = debug_multimodule_mock();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        let p = mock.invocation().project().unwrap();
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        persist("/project", &State { enabled: true, jar_stale: true, ..Default::default() }).unwrap();
        let started = std::time::Instant::now();
        let msg = run_service(&p, "/project", &c).unwrap().unwrap();
        eprintln!("METRIC warm_prepare_ms={}", started.elapsed().as_millis());
        assert!(started.elapsed().as_millis() < 500, "暖启动准备应 <500ms: {:?}", started.elapsed());
        assert!(msg.contains("已请求运行服务"), "{msg}");
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["app"], "有效 Exploded 绝不触发 package/deps");
        assert!(!mock.configuration_runs()[0].3, "echo 引擎 Exploded app 入口不请求 Java 调试器");
        let argfile = p.read_file(exploded::ARGFILE).unwrap();
        assert!(argfile.contains("/project/app/target/classes") && argfile.contains("\ndemo.DemoApplication\n"), "{argfile}");
        assert!(prepare_debug_launch(&p, "/project", &c).unwrap().is_none(), "有效 Exploded 不进入托管 JAR 准备");
        let mut ext = c.clone();
        ext.launch = "java".into();
        ext.java_args = vec!["-jar".into(), "C:/External/manual.jar".into()];
        save("/project", &ext).unwrap();
        let entries = configs("/project", &ext, &["-javaagent:/agent.jar".into()]).unwrap();
        let app = entries.iter().find(|e| e.id == "app").unwrap();
        assert!(app.args.contains(&"C:/External/manual.jar".to_string()), "外部 JAR 必须原样保留: {:?}", app.args);
        assert!(!app.args.iter().any(|a| a.starts_with('@')), "外部 JAR 不改用 Exploded: {:?}", app.args);
    }

    #[test]
    fn exploded_mode_never_reports_stale_jar_false_positive() {
        let (mock, mut c) = debug_multimodule_mock();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        let p = mock.invocation().project().unwrap();
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        let mut s = State { enabled: true, jar_stale: true, ..Default::default() };
        assert!(
            check_running_stale_jar(Some(&p), "/project", &c, &mut s).is_none(),
            "Exploded 模式不启动 JAR，不得显示旧 JAR 误报"
        );
    }

    #[test]
    fn echo_engine_app_entry_is_not_debugged() {
        let (mock, mut c) = debug_multimodule_mock();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        let p = mock.invocation().project().unwrap();
        let msg = run_service(&p, "/project", &c).unwrap().unwrap();
        assert!(msg.contains("已请求运行服务"), "{msg}");
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["app"]);
        assert!(!runs[0].3, "echo 引擎 app 入口不得请求 Java 调试");
    }

    #[test]
    fn debug_run_service_requires_java_debugger_and_failure_allows_retry_without_downgrade() {
        let (mock, c) = debug_multimodule_mock();
        mock.add_file("app/target/app.jar", "jar");
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        let p = mock.invocation().project().unwrap();
        let err = run_service(&p, "/project", &c).unwrap_err().to_string();
        assert!(!err.is_empty());
        let s = read("/project").unwrap();
        assert!(s.pending_run.is_none() && s.app_running.is_none(), "调试启动失败必须清除请求占位");
        assert_eq!(s.last_run_ok, Some(false));
        assert!(mock.configuration_runs().is_empty(), "调试失败不得降级为普通运行");
        let banner = ui_message_banner("/project");
        assert!(banner.contains("运行服务请求失败") && banner.contains("未请求到 Java 调试器") && banner.contains("未降级"), "{banner}");

        set_debug_app_execution(&mock);
        let retry = run_service(&p, "/project", &c).unwrap().unwrap();
        assert!(retry.contains("已请求运行服务"), "{retry}");
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, "app");
        assert!(runs[0].3, "失败恢复后的 app 启动必须请求 Java 调试器");
    }

    #[test]
    fn deps_ready_app_start_failure_is_explicit_and_retryable_without_downgrade() {
        let (mock, mut c) = debug_multimodule_mock();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
            PluginRunConfiguration { id: "deps".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
            PluginRunConfiguration { id: "javac".into(), program: "java".into(), ..Default::default() },
            PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
        ]);
        let p = mock.invocation().project().unwrap();
        let key = exploded::fingerprint(&p, "/project", &c);
        persist("/project", &State {
            enabled: true,
            deps_running: Some("mock-deps-1".into()),
            deps_key: Some(key),
            deps_start_after: true,
            deps_main_class: Some("demo.DemoApplication".into()),
            ..Default::default()
        }).unwrap();
        mock.add_file("app/target/echo-deps.cp", "/project/common/target/classes\n");
        let done_id = "mock-deps-1".to_owned();
        events(&[Event::Other {
            kind: "run-started".into(),
            data: serde_json::json!({"id":done_id,"config":"deps","debug":false}).to_string(),
        }], &mock.invocation());
        events(&[Event::Other {
            kind: "run-exited".into(),
            data: serde_json::json!({"id":done_id,"config":"deps","status":0,"killed":false}).to_string(),
        }], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.deps_running.is_none() && s.pending_run.is_none() && s.app_running.is_none());
        assert_eq!(s.last_run_ok, Some(false));
        assert!(mock.configuration_runs().is_empty(), "依赖就绪后的调试启动失败不得降级为普通 app run");
        let banner = ui_message_banner("/project");
        assert!(banner.contains("依赖已生成但启动服务请求失败") && banner.contains("未请求到 Java 调试器") && banner.contains("未降级"), "{banner}");

        mock.add_file("app/target/app.jar", "jar");
        set_debug_app_execution(&mock);
        let retry = run_service(&p, "/project", &c).unwrap().unwrap();
        assert!(retry.contains("已请求运行服务"), "{retry}");
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, "app");
        assert!(runs[0].3, "失败恢复后的 app 入口必须请求 Java 调试器");
    }

    #[test]
    fn fast_compile_runs_as_background_javac_and_falls_back_once_to_maven() {
        let (mock, c) = debug_multimodule_mock();
        let p = mock.invocation().project().unwrap();
        // 指向未授权的 JDK 路径，明确走“常驻 javac 不可用 -> 原后台 javac”回退路径。
        mock.set_setting("javaPath", "\"Z:/missing-jdk/bin/java.exe\"");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        mock.add_file("app/target/classes/demo/Other.class", "cafe");
        mock.on_command("file.save", |_| Ok(None));
        persist("/project", &State {
            enabled: true,
            dirty_at: Some(now()),
            pending: BTreeSet::from(["/project/app/src/main/java/demo/Other.java".to_owned()]),
            ..Default::default()
        }).unwrap();
        let msg = manual(&p, &c).unwrap().unwrap();
        assert!(msg.contains("已受理") || msg.contains("正在编译"), "{msg}");
        let runs = mock.configuration_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].1, "javac");
        assert!(!runs[0].3, "javac 辅助命令不调试");
        assert!(runs[0].2.iter().any(|a| a.contains("@") && a.ends_with("javac.argfile")), "{:?}", runs[0].2);
        assert!(mock.process_runs().is_empty(), "回调内不能同步执行 mvn/javac");
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && s.javac_module.as_deref() == Some("app"), "后台 javac 任务应被跟踪");
        // 重复点击被去重。
        assert!(manual(&p, &c).unwrap().unwrap().contains("正在进行中"));
        assert_eq!(mock.configuration_runs().len(), 1);
        // javac 失败：只回退一次 Maven 编译。
        let javac_id = runs[0].0.clone();
        let failed = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":javac_id,"config":"javac","status":1,"killed":false}).to_string() };
        events(&[failed], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["javac", "compile"]);
        assert!(!runs[1].3, "回退 Maven 编译不调试");
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && s.javac_module.is_none());
        // 成功路径：写出的 class 通过校验后按正常编译完成交接。
        let ok_id = runs[1].0.clone();
        // 模拟 Maven 实际写出的目标 class 内容已变化（无时间戳环境下以内容指纹作为更新证据）。
        mock.add_file("app/target/classes/demo/Other.class", "beef");
        let ok = Event::Other { kind: "run-exited".into(), data: serde_json::json!({"id":ok_id,"config":"compile","status":0,"killed":false}).to_string() };
        events(&[ok], &mock.invocation());
        assert!(read("/project").unwrap().last_compile_ok == Some(true));
    }

    #[test]
    fn resident_javac_starts_without_host_run_and_releases_on_project_close_with_late_change_pending() {
        let (mock, c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        let p = mock.invocation().project().unwrap();
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        mock.add_file("app/target/classes/demo/Other.class", "cafe");
        mock.on_command("file.save", |_| Ok(None));
        persist("/project", &State {
            enabled: true,
            dirty_at: Some(now()),
            pending: BTreeSet::from(["/project/app/src/main/java/demo/Other.java".to_owned()]),
            ..Default::default()
        }).unwrap();
        let msg = manual(&p, &c).unwrap().unwrap();
        assert!(msg.contains("已受理") || msg.contains("正在编译") || msg.contains("常驻"), "{msg}");
        let s = read("/project").unwrap();
        assert!(s.running.as_deref().is_some_and(|id| id.starts_with("javac-server:")), "应走常驻 javac 会话: {:?}", s.running);
        assert!(s.javac_args.iter().any(|a| a.contains("@") && a.ends_with("javac.argfile")), "需保留回退原后台 javac 参数");
        assert!(mock.configuration_runs().is_empty(), "常驻路径不得再创建宿主 javac run");
        assert!(mock.process_runs().is_empty(), "回调内不得同步执行进程");
        let timer_id = compiler::poll_timer_id("/project");
        assert!(mock.timers().contains_key(&timer_id), "必须调度非阻塞轮询定时器");
        assert!(compiler::pending_seq("/project").is_some());
        // 常驻编译期间新改动继续合并进 pending，不启动第二个编译。
        mock.add_file("app/src/main/java/demo/Late.java", "package demo; class Late {}");
        events(&[Event::FileSaved("/project/app/src/main/java/demo/Late.java".into())], &mock.invocation());
        let during = read("/project").unwrap();
        assert!(during.pending.iter().any(|p| p.ends_with("Late.java")), "编译期间新改动必须合并等待下一轮");
        assert!(mock.configuration_runs().is_empty());
        // 项目关闭必须释放常驻进程与轮询定时器。
        events(&[Event::ProjectClosed("/project".into())], &mock.invocation());
        assert_eq!(compiler::pending_seq("/project"), None);
        assert!(!mock.timers().contains_key(&timer_id), "项目关闭应取消轮询定时器");
    }

    #[test]
    fn compiler_timer_with_missing_session_falls_back_without_stuck_busy_state() {
        let (mock, c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        mock.add_file("app/target/classes/demo/Other.class", "cafe");
        mock.on_command("file.save", |_| Ok(None));
        let file = "/project/app/src/main/java/demo/Other.java".to_owned();
        persist("/project", &State {
            enabled: true,
            running: Some("javac-server:1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([file.clone()]),
            javac_files: vec![file.clone()],
            javac_module: Some("app".into()),
            javac_args: vec!["-m".into(), "jdk.compiler/com.sun.tools.javac.Main".into(), "@/project/.echo-agent/javac.argfile".into()],
            ..Default::default()
        }).unwrap();
        assert!(compiler::pending_seq("/project").is_none(), "模拟会话已丢失但状态仍在途");
        // 定时器触发但会话缺失：按现有不可用路径回退原后台 javac，不能遗留 javac-server 忙态。
        events(&[Event::Timer(compiler::poll_timer_id("/project"))], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["javac"]);
        let s = read("/project").unwrap();
        assert!(s.running.as_deref().is_some_and(|id| !id.starts_with("javac-server:")), "必须回退到明确可结算的运行任务: {:?}", s.running);
        assert!(s.javac_module.as_deref() == Some("app"), "回退任务仍需保留产物核验目标");
    }

    #[test]
    fn resident_javac_success_result_runs_process_exited_without_maven_and_allows_next_compile() {
        let (mock, mut c) = debug_multimodule_mock();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        mock.add_file("app/target/classes/demo/Other.class", "cafe");
        mock.on_command("file.save", |_| Ok(None));
        let file = "/project/app/src/main/java/demo/Other.java".to_owned();
        let file_key = path_key(&file);
        let started_at = now().saturating_sub(500);
        persist("/project", &State {
            enabled: true,
            running: Some("javac-server:1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([file.clone()]),
            javac_files: vec![file],
            javac_module: Some("app".into()),
            javac_args: vec!["-m".into(), "jdk.compiler/com.sun.tools.javac.Main".into(), "@/project/.echo-agent/javac.argfile".into()],
            compile_started_at: Some(started_at),
            ..Default::default()
        }).unwrap();
        // Child write 回声携带完整 RESULT 行：覆盖 host::Child 输出 -> poll -> process_exited 全链路。
        let argfile = "\n@@ECHO-JAVAC-RESULT@@ {\"seq\":1,\"exit\":0,\"javac_ms\":42,\"reused\":true}\n";
        let p = mock.invocation().project().unwrap();
        assert_eq!(compiler::submit(&p, "/project", "java", "/openidea/plugin-data/mock/files/echo-agent-good.jar", argfile, now()).unwrap(), 1);
        events(&[Event::Timer(compiler::poll_timer_id("/project"))], &mock.invocation());
        assert!(mock.configuration_runs().is_empty(), "常驻 javac 成功不得启动 Maven: {:?}", mock.configuration_runs());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true), "成功结果必须走 process_exited 结算");
        assert_eq!(s.last_compiler_diag.as_deref(), Some("实际 javac 42ms，复用文件管理器"));
        assert!(s.last_compile_ms.unwrap_or(0) >= 500, "原总耗时字段必须保留: {:?}", s.last_compile_ms);
        assert_eq!(s.last_single_file.as_deref(), Some(file_key.as_str()));
        assert_eq!(s.last_compile_started_at, Some(started_at));
        assert!(s.running.is_none() && !s.inflight_active, "编译忙态必须清除: {:?}", s.running);
        assert!(s.javac_module.is_none() && s.javac_files.is_empty());
        // 后续可继续编译：新待编译文件仍走常驻会话，不落回 Maven。
        mock.add_file("app/src/main/java/demo/Next.java", "package demo; public class Next { int v = 2; }");
        mock.add_file("app/target/classes/demo/Next.class", "cafe");
        let next = "/project/app/src/main/java/demo/Next.java".to_owned();
        let mut queued = read("/project").unwrap();
        queued.enabled = true;
        queued.dirty_at = Some(now());
        queued.pending = BTreeSet::from([next]);
        persist("/project", &queued).unwrap();
        let _ = manual(&p, &c).unwrap();
        let s = read("/project").unwrap();
        assert!(s.running.as_deref().is_some_and(|id| id.starts_with("javac-server:")), "{:?}", s.running);
        assert!(compiler::pending_seq("/project").is_some(), "后续编译应提交到常驻会话");
        assert!(mock.configuration_runs().is_empty(), "后续编译同样不应启动 Maven");
        compiler::release_now("/project");
    }

    #[test]
    fn resident_javac_failure_falls_back_to_maven_and_recovers_after_fix() {
        let (mock, c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Broken.java", "package demo; public class Broken { int v = ; }");
        mock.on_command("file.save", |_| Ok(None));
        let file = "/project/app/src/main/java/demo/Broken.java".to_owned();
        persist("/project", &State {
            enabled: true,
            running: Some("javac-server:1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([file.clone()]),
            javac_files: vec![file],
            javac_module: Some("app".into()),
            javac_args: vec!["-m".into(), "jdk.compiler/com.sun.tools.javac.Main".into(), "@/project/.echo-agent/javac.argfile".into()],
            compile_started_at: Some(now()),
            ..Default::default()
        }).unwrap();
        // 退出 0 但目标 class 缺失：按现有产物核验判失败并只回退一次 Maven 编译。
        let argfile = "\n@@ECHO-JAVAC-RESULT@@ {\"seq\":1,\"exit\":0}\n";
        let p = mock.invocation().project().unwrap();
        assert_eq!(compiler::submit(&p, "/project", "java", "/openidea/plugin-data/mock/files/echo-agent-good.jar", argfile, now()).unwrap(), 1);
        events(&[Event::Timer(compiler::poll_timer_id("/project"))], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["compile"], "常驻 javac 失败应回退一次 Maven 编译: {runs:?}");
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && !s.running.as_deref().unwrap().starts_with("javac-server:"));
        // 修正后 Maven 编译成功，恢复可编译状态。
        mock.add_file("app/target/classes/demo/Broken.class", "cafe");
        let done = Event::Other {
            kind: "run-exited".into(),
            data: serde_json::json!({"id": runs[0].0, "config": "compile", "status": 0, "killed": false}).to_string(),
        };
        events(&[done], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true));
        assert!(s.running.is_none());
    }

    #[test]
    fn stale_target_class_is_rejected_by_javac_and_still_blocks_maven_handoff() {
        let (mock, c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        let class_rel = "app/target/classes/demo/Other.class";
        mock.add_file(class_rel, "same-bytes");
        fast::set_test_modified(class_rel, Some(100));
        mock.on_command("file.save", |_| Ok(None));
        let file = "/project/app/src/main/java/demo/Other.java".to_owned();
        let baseline = vec![fast::TargetBaseline {
            class: class_rel.to_owned(),
            existed: true,
            modified: Some(100),
            content: None,
        }];
        persist("/project", &State {
            enabled: true,
            running: Some("javac-server:1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([file.clone()]),
            javac_files: vec![file.clone()],
            javac_module: Some("app".into()),
            javac_args: vec!["-m".into(), "jdk.compiler/com.sun.tools.javac.Main".into(), "@/project/.echo-agent/javac.argfile".into()],
            compile_baseline: baseline,
            compile_started_at: Some(now()),
            ..Default::default()
        }).unwrap();
        // 常驻 javac 退出 0，但目标 class 时间戳未更新：不得报成功，按原流程只回退一次 Maven。
        let argfile = "\n@@ECHO-JAVAC-RESULT@@ {\"seq\":1,\"exit\":0}\n";
        let p = mock.invocation().project().unwrap();
        assert_eq!(compiler::submit(&p, "/project", "java", "/openidea/plugin-data/mock/files/echo-agent-good.jar", argfile, now()).unwrap(), 1);
        events(&[Event::Timer(compiler::poll_timer_id("/project"))], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["compile"], "旧 class 未更新必须回退 Maven");
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && !s.running.as_deref().unwrap().starts_with("javac-server:"));
        assert_eq!(s.compile_baseline.len(), 1, "回退 Maven 仍需保留本轮编译前基线");
        // Maven 也退出 0 但旧 class 依然未更新：不得标记成功或交接热重定义。
        let done = Event::Other {
            kind: "run-exited".into(),
            data: serde_json::json!({"id": runs[0].0, "config": "compile", "status": 0, "killed": false}).to_string(),
        };
        events(&[done], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(false), "Maven 未更新目标 class 时不得误报成功");
        assert!(s.compile_issues.iter().any(|i| i.reason.contains("本轮编译未更新目标 class")), "{:?}", s.compile_issues);
        assert!(!mock.timers().contains_key(&reload_timer_id("/project")), "Maven 未更新时不得交接宿主热重定义");
        assert!(s.pending.contains(&file), "未成功的编译必须保留待编译改动");
    }

    #[test]
    fn warm_decide_project_isolation_for_deps_state() {
        let a = "/project-a";
        let b = "/project-b";
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events"]);
        mock.add_project(a);
        mock.add_project(b);
        persist(a, &State { enabled: true, deps_running: Some("a-deps".into()), deps_start_after: true, ..Default::default() }).unwrap();
        persist(b, &State { enabled: true, ..Default::default() }).unwrap();
        assert_eq!(read(a).unwrap().deps_running.as_deref(), Some("a-deps"));
        assert!(read(b).unwrap().deps_running.is_none());
    }

    #[test]
    fn bulk_file_events_merge_by_project_filter_dedupe_and_keep_agent_status_once() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:java",
        ]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() }]);
        let source = "/project/app/src/main/java/demo/App.java";
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 1; }");
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine": "echo", "mode": "reload", "state": "restart_required", "pending_restart": true,
            "updated_at": 1700000000000u64, "class": "demo.App", "message": "Restart required"
        }).to_string());
        let app_id = host::start_run("app", &[], false).unwrap();
        persist("/project", &State { enabled: true, app_running: Some(app_id.clone()), ..Default::default() }).unwrap();

        let mut events_batch = Vec::new();
        for _ in 0..800 {
            events_batch.push(Event::FileSaved(source.to_owned()));
            events_batch.push(Event::DocumentChanged(openidea_plugin::DocumentChanged {
                path: source.to_owned(), ..Default::default()
            }));
            events_batch.push(Event::FileSaved("/project/other/src/main/java/Other.java".to_owned()));
        }
        events_batch.push(Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec![],
            modified: vec![
                source.to_owned(),
                source.replace('/', "\\"),
                "/project/.echo-agent/status.json".to_owned(),
                "/project/.echo-agent/status.json".to_owned(),
            ],
            removed: vec!["/project/app/target/classes/demo/App.class".to_owned()],
            ..Default::default()
        }));
        let started = std::time::Instant::now();
        events(&events_batch, &mock.invocation());
        eprintln!("METRIC bulk_events_count={} elapsed_ms={}", events_batch.len(), started.elapsed().as_millis());
        assert!(started.elapsed() < std::time::Duration::from_millis(2_000), "大批量事件处理不应退化: {:?}", started.elapsed());
        let s = read("/project").unwrap();
        assert_eq!(s.pending.len(), 1, "同一路径重复事件只入队一次且不读无关路径: {:?}", s.pending);
        assert!(s.pending.iter().all(|p| p.ends_with("App.java")), "{:?}", s.pending);
        assert!(s.dirty_at.is_some());
        assert!(s.compile_issues.is_empty(), "保存/文件事件不做编译产物扫描");
        assert!(s.last_agent_restart_at.is_some(), "Agent 状态文件仍需处理");
        assert!(mock.stopped_runs().is_empty(), "Agent 状态提示不得停止服务");
        assert_eq!(mock.configuration_runs().len(), 1, "Agent 状态提示不得创建新 run");
        assert_eq!(s.app_running.as_deref(), Some(app_id.as_str()));
        assert!(!s.fingerprints.keys().any(|p| p.contains("Other.java")), "无关路径先被过滤");
    }

    #[test]
    fn paused_file_events_do_not_read_source_or_enqueue_changes() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events",
        ]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App { int v = 1; }");
        persist("/project", &State {
            enabled: false,
            manual_override: Some(false),
            ..Default::default()
        }).unwrap();
        let batch: Vec<Event> = (0..200)
            .map(|_| Event::FileSaved("/project/app/src/main/java/demo/App.java".into()))
            .collect();
        events(&batch, &mock.invocation());
        let s = read("/project").unwrap();
        assert!(!s.enabled);
        assert!(s.pending.is_empty() && s.pending_resources.is_empty());
        assert!(s.dirty_at.is_none());
        assert!(s.fingerprints.is_empty(), "暂停状态不读取源码指纹");
        assert!(s.compile_issues.is_empty());
    }

    #[test]
    fn compile_exit_checks_only_changed_targets_and_explicit_check_still_covers_all() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.modules.push(Module {
            path: "lib".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        });
        save("/project", &c).unwrap();
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        mock.add_file("lib/src/main/java/demo/Lib.java", "package demo; class Lib {}");
        persist("/project", &State {
            enabled: true,
            running: Some("c1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from(["/project/app/src/main/java/demo/App.java".to_owned()]),
            ..Default::default()
        }).unwrap();
        let p = mock.invocation().project().unwrap();
        let done = openidea_plugin::RunExited { id: "c1".into(), config: "compile".into(), status: Some(0), killed: false };
        process_exited("/project", &done, true).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true), "只复检本次命中模块且该模块正常");
        assert!(s.compile_issues.is_empty(), "未变更模块不在编译退出回调里全仓扫描");
        assert!(mock.timers().contains_key(&reload_timer_id("/project")), "目标正常可继续交接");

        let checked = check(&p, "/project", &c).unwrap();
        assert!(checked.contains("lib") && checked.contains("classes 目录不存在"), "{checked}");
        let s = read("/project").unwrap();
        assert_eq!(s.compile_issues.iter().map(|i| i.module.as_str()).collect::<Vec<_>>(), vec!["lib"]);
        assert_eq!(s.last_compile_ok, Some(false));
    }

    #[test]
    fn compile_exit_preserves_existing_issues_and_never_reports_false_success() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let existing = CompileIssue {
            module: "lib".into(), classes: "lib/target/classes".into(), reason: "classes 目录不存在".into(),
            stale_old: None, stale_new: None,
        };
        persist("/project", &State {
            enabled: true,
            running: Some("c1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from(["/project/app/src/main/java/demo/App.java".to_owned()]),
            compile_issues: vec![existing.clone()],
            ..Default::default()
        }).unwrap();
        let p = mock.invocation().project().unwrap();
        let done = openidea_plugin::RunExited { id: "c1".into(), config: "compile".into(), status: Some(0), killed: false };
        process_exited("/project", &done, true).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(false), "已有异常不得被本次局部正常误报为成功");
        assert_eq!(s.compile_issues, vec![existing.clone()]);
        assert!(!s.reload_pending && mock.timers().is_empty(), "存在异常不得交接宿主重定义");

        persist("/project", &State {
            enabled: true,
            running: Some("c2".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from(["/project/app/src/main/java/demo/App.java".to_owned()]),
            ..Default::default()
        }).unwrap();
        let failed = openidea_plugin::RunExited { id: "c2".into(), config: "compile".into(), status: Some(1), killed: false };
        process_exited("/project", &failed, true).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(false), "非零退出必须报失败");
        assert!(s.pending.iter().any(|p| p.ends_with("App.java")), "失败后恢复在途改动以便重试");
        let _ = p;
    }

    #[test]
    fn compile_exit_large_module_single_file_does_not_scan_or_read_other_sources() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let changed = "/project/app/src/main/java/demo/App.java";
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        // 同模块大量未复检源码都没有对应 class；旧实现按模块 diagnose 会遍历并误报缺失。
        for i in 0..2000 {
            let name = format!("Gen{i:04}");
            mock.add_file(
                &format!("app/src/main/java/demo/gen/{name}.java"),
                &format!("package demo.gen; class {name} {{ int v = {i}; }}"),
            );
        }
        persist("/project", &State {
            enabled: true,
            running: Some("c1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([changed.to_owned()]),
            ..Default::default()
        }).unwrap();
        let started = std::time::Instant::now();
        let done = openidea_plugin::RunExited { id: "c1".into(), config: "compile".into(), status: Some(0), killed: false };
        process_exited("/project", &done, true).unwrap();
        eprintln!("METRIC single_file_compile_exit_ms={}", started.elapsed().as_millis());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true), "只校验变更单文件，不应读取/判定同模块其他源码");
        assert!(s.compile_issues.is_empty(), "其他未编译源码不应被扫描为缺失：{:?}", s.compile_issues);
        assert!(s.running.is_none() && !s.compile_requested && !s.inflight_active);
        assert!(s.inflight_pending.is_empty() && s.inflight_resources.is_empty());
        assert!(mock.timers().contains_key(&reload_timer_id("/project")), "单文件产物正常应继续交接重定义");
    }

    #[test]
    fn fast_javac_success_large_module_single_file_does_not_scan_or_read_other_sources() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let changed = "/project/app/src/main/java/demo/App.java";
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        for i in 0..2000 {
            let name = format!("Gen{i:04}");
            mock.add_file(
                &format!("app/src/main/java/demo/gen/{name}.java"),
                &format!("package demo.gen; class {name} {{ int v = {i}; }}"),
            );
        }
        persist("/project", &State {
            enabled: true,
            running: Some("j1".into()),
            javac_module: Some("app".into()),
            javac_files: vec![changed.to_owned()],
            inflight_active: true,
            inflight_pending: BTreeSet::from([changed.to_owned()]),
            ..Default::default()
        }).unwrap();
        let started = std::time::Instant::now();
        let done = openidea_plugin::RunExited { id: "j1".into(), config: "javac".into(), status: Some(0), killed: false };
        process_exited("/project", &done, true).unwrap();
        eprintln!("METRIC single_file_javac_exit_ms={}", started.elapsed().as_millis());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true), "javac 成功路径只校验本次变更单文件");
        assert!(s.compile_issues.is_empty(), "其他未编译源码不应被扫描为缺失：{:?}", s.compile_issues);
        assert!(s.running.is_none() && !s.compile_requested && !s.inflight_active);
        assert!(s.javac_files.is_empty() && s.javac_module.is_none());
        assert!(s.inflight_pending.is_empty() && s.inflight_resources.is_empty());
        assert!(mock.timers().contains_key(&reload_timer_id("/project")), "单文件产物正常应继续交接重定义");
    }

    #[test]
    fn targeted_java_diagnosis_keeps_unchecked_same_module_issue_and_empty_never_scans() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let existing = CompileIssue {
            module: "app".into(),
            classes: "app/target/classes".into(),
            reason: "classes 缺少源码声明路径对应的 class：app/target/classes/demo/Other.class".into(),
            stale_old: None,
            stale_new: None,
        };
        persist("/project", &State {
            enabled: true,
            running: Some("c1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from(["/project/app/src/main/java/demo/App.java".to_owned()]),
            compile_issues: vec![existing.clone()],
            ..Default::default()
        }).unwrap();
        let done = openidea_plugin::RunExited { id: "c1".into(), config: "compile".into(), status: Some(0), killed: false };
        process_exited("/project", &done, true).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.compile_issues, vec![existing], "未复检的同模块异常必须保留");
        assert_eq!(s.last_compile_ok, Some(false));
        assert!(mock.timers().is_empty(), "保留异常时不得交接宿主重定义");
    }

    #[test]
    fn targeted_java_diagnosis_propagates_read_errors_and_empty_set_returns_without_scan() {
        let mock = MockHost::install().with_capabilities(&["storage"]);
        mock.set_project_root(Some("/project"));
        let p = mock.invocation().project().unwrap();
        let c = crate::tests::config();
        let files = vec!["/project/app/src/main/java/demo/App.java".to_owned()];
        let err = diagnose_java_files(&p, "/project", &c, &files).unwrap_err();
        assert!(err.to_string().contains("project.read"), "读取/存在性错误必须返回失败而不是误报成功：{err}");
        let empty = diagnose_java_files(&p, "/project", &c, &[]).unwrap();
        assert!(empty.issues.is_empty() && empty.checked.is_empty(), "空集合不得回退全量扫描");
    }

    fn module(path: &str) -> Module {
        Module {
            path: path.into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        }
    }

    #[test]
    fn windows_paths_compare_ignore_case_and_preserve_spelling_from_event_to_recheck() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        let root = "C:/Project";
        mock.set_project_root(Some(root));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.modules = vec![module("ruoyi-modules/ruoyi-oaV2")];
        save(root, &c).unwrap();
        let source = "C:/Project/ruoyi-modules/ruoyi-oaV2/src/main/java/demo/Oa.java";
        mock.add_file("ruoyi-modules/ruoyi-oaV2/src/main/java/demo/Oa.java", "package demo; class Oa {}");
        mock.add_file("ruoyi-modules/ruoyi-oaV2/target/classes/demo/Oa.class", "cafe");
        mock.add_dir("ruoyi-modules/ruoyi-oaV2/target/classes");
        assert_eq!(rel_from_abs(root, source).as_deref(), Some("ruoyi-modules/ruoyi-oaV2/src/main/java/demo/Oa.java"),
            "Windows 根路径比较忽略大小写，但保留原始模块/文件拼写");
        assert_eq!(module_for_path(root, source, &c).as_deref(), Some("ruoyi-modules/ruoyi-oaV2"));
        assert_eq!(
            module_for_path(root, "C:/Project/RUOYI-MODULES/RUOYI-OAV2/src/main/java/demo/Oa.java", &c).as_deref(),
            Some("ruoyi-modules/ruoyi-oaV2"),
            "比较忽略大小写，返回配置里的原始模块拼写"
        );
        events(&[Event::FileSaved(source.into())], &mock.invocation());
        let s = read(root).unwrap();
        assert!(s.pending.iter().any(|p| p == source), "入队必须保留原始文件拼写：{:?}", s.pending);
        assert!(s.fingerprints.keys().any(|k| k == &canonical_root(source)), "指纹键仍按项目隔离且忽略大小写");

        persist(root, &State {
            enabled: true,
            running: Some("c1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([source.to_owned()]),
            ..Default::default()
        }).unwrap();
        let done = openidea_plugin::RunExited { id: "c1".into(), config: "compile".into(), status: Some(0), killed: false };
        process_exited(root, &done, true).unwrap();
        let s = read(root).unwrap();
        assert_eq!(s.last_compile_ok, Some(true), "大写模块路径应能从事件入队走到编译复检通过：{:?}", s.compile_issues);
        assert!(s.compile_issues.is_empty());
    }

    #[test]
    fn partial_success_never_clears_module_issue_and_single_file_missing_recovers_file_level_issue() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let app = "/project/app/src/main/java/demo/App.java";
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        let module_issue = CompileIssue {
            module: "app".into(), classes: "app/target/classes".into(),
            reason: "classes 无 class 文件（仅资源或空）".into(), stale_old: None, stale_new: None,
        };
        let checked = CheckedJavaFile {
            module: "app".into(),
            old_class: "app/target/classes/demo/App.class".into(),
            new_class: Some("app/target/classes/demo/App.class".into()),
        };
        assert!(!issue_matches_checked_file(&module_issue, &checked), "模块级异常不得被单文件复检命中清除");
        persist("/project", &State {
            enabled: true,
            running: Some("c1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([app.to_owned()]),
            compile_issues: vec![module_issue.clone()],
            ..Default::default()
        }).unwrap();
        process_exited("/project", &openidea_plugin::RunExited {
            id: "c1".into(), config: "compile".into(), status: Some(0), killed: false,
        }, true).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.compile_issues, vec![module_issue], "单文件局部成功不得清除模块级异常");
        assert_eq!(s.last_compile_ok, Some(false));
        assert!(mock.timers().is_empty());

        let missing = "/project/app/src/main/java/demo/Missing.java";
        mock.add_file("app/src/main/java/demo/Missing.java", "package demo; class Missing {}");
        persist("/project", &State {
            enabled: true,
            running: Some("c2".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([missing.to_owned()]),
            ..Default::default()
        }).unwrap();
        process_exited("/project", &openidea_plugin::RunExited {
            id: "c2".into(), config: "compile".into(), status: Some(0), killed: false,
        }, true).unwrap();
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(false));
        let expected = missing_class_reason("app/target/classes/demo/Missing.class");
        assert_eq!(s.compile_issues.len(), 1, "{:?}", s.compile_issues);
        assert_eq!(s.compile_issues[0].reason, expected, "单文件缺失要记录文件级 class 路径原因，而不是泛化模块原因");

        mock.add_file("app/target/classes/demo/Missing.class", "cafe");
        persist("/project", &State {
            enabled: true,
            running: Some("c3".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([missing.to_owned()]),
            compile_issues: s.compile_issues.clone(),
            ..Default::default()
        }).unwrap();
        process_exited("/project", &openidea_plugin::RunExited {
            id: "c3".into(), config: "compile".into(), status: Some(0), killed: false,
        }, true).unwrap();
        let s = read("/project").unwrap();
        assert!(s.compile_issues.is_empty(), "修复该文件后文件级异常应能恢复清除：{:?}", s.compile_issues);
        assert_eq!(s.last_compile_ok, Some(true));
        assert!(mock.timers().contains_key(&reload_timer_id("/project")));
    }

    #[test]
    fn targeted_diagnosis_verifies_same_name_legitimate_declaration_only_on_conflict() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.modules = vec![module("app")];
        let source = "app/src/main/java/a/Foo.java";
        let old_class = "app/target/classes/a/Foo.class";
        let new_class = "app/target/classes/b/Foo.class";
        mock.add_file(source, "package b; public class Foo {}");
        mock.add_file("app/src/main/java/x/Foo.java", "package a; public class Foo {}");
        mock.add_dir("app/target/classes");
        mock.add_file(old_class, "old");
        mock.add_file(new_class, "new");
        let p = mock.invocation().project().unwrap();
        let files = vec![format!("/project/{source}")];
        let diag = diagnose_java_files(&p, "/project", &c, &files).unwrap();
        assert!(diag.issues.is_empty(), "同名其他源码合法声明旧包时增量诊断不得误报迁包残留：{:?}", diag.issues);

        mock.add_file("app/src/main/java/x/Foo.java", "package z; public class Foo {}");
        let diag = diagnose_java_files(&p, "/project", &c, &files).unwrap();
        assert_eq!(diag.issues.len(), 1, "没有合法同名声明时必须保留真残留检测：{:?}", diag.issues);
        assert_eq!(diag.issues[0].stale_old.as_deref(), Some(old_class));
        assert_eq!(diag.issues[0].stale_new.as_deref(), Some(new_class));
    }

    #[test]
    fn reactor_cache_is_per_project_invalidates_on_pom_changes_reopen_and_config_and_manual_check_is_fresh() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read",
        ]);
        let a = "/work/a";
        let b = "/work/b";
        mock.add_project(b);
        mock.set_project_root(Some(a));
        let mut c = crate::tests::config();
        c.modules = vec![module("a"), module("a/sub"), module("a/deep")];
        save(a, &c).unwrap();
        save(b, &c).unwrap();
        for (dir, name) in [("a", "A"), ("a/sub", "SUB"), ("a/deep", "DEEP")] {
            mock.add_file(&format!("{dir}/src/main/java/demo/{name}.java"), &format!("package demo; class {name} {{}}"));
        }
        let pa = mock.invocation().project().unwrap();
        let sub_file = vec![format!("{a}/a/sub/src/main/java/demo/SUB.java")];
        let deep_file = vec![format!("{a}/a/deep/src/main/java/demo/DEEP.java")];
        subscribe().unwrap();
        let saved = mock.path_subscriptions();
        assert!(saved["file-saved"].iter().any(|g| g == "pom.xml") && saved["file-saved"].iter().any(|g| g == "**/pom.xml"),
            "file-saved 必须订阅根与嵌套 pom.xml: {:?}", saved["file-saved"]);
        assert!(saved["files-changed"].iter().any(|g| g == "pom.xml") && saved["files-changed"].iter().any(|g| g == "**/pom.xml"),
            "files-changed 必须订阅根与嵌套 pom.xml: {:?}", saved["files-changed"]);
        let pom_saved = |root: &str, rel: &str| {
            events(&[Event::FileSaved(format!("{root}/{rel}"))], &mock.invocation());
        };
        let pom_changed = |root: &str, rel: &str| {
            events(&[Event::FilesChanged(openidea_plugin::FilesChanged {
                created: vec![], modified: vec![format!("{root}/{rel}")], removed: vec![], ..Default::default()
            })], &mock.invocation());
        };
        // 根 pom 缺失时沿用旧行为逐个模块检查；新增根 pom 后缓存失效并按 reactor 过滤。
        assert_eq!(diagnose_java_files(&pa, a, &c, &deep_file).unwrap().issues.len(), 1, "根 pom 缺失时按旧行为检查");
        mock.add_file("pom.xml", "<project><modules><module>a</module></modules></project>");
        pom_saved(a, "pom.xml");
        assert!(scoped_get(REACTOR_PREFIX, a).unwrap().is_none(), "根 pom 保存事件必须先于无关文件过滤失效缓存");
        assert!(diagnose_java_files(&pa, a, &c, &deep_file).unwrap().issues.is_empty(), "新增根 pom 后缓存失效");
        // a/pom.xml 从缺失到新增列出 sub：嵌套 pom 新增也必须失效。
        assert!(diagnose_java_files(&pa, a, &c, &sub_file).unwrap().issues.is_empty(), "a/pom 缺失时 sub 不在 reactor");
        mock.add_file("a/pom.xml", "<project><modules><module>sub</module></modules></project>");
        pom_changed(a, "a/pom.xml");
        assert!(scoped_get(REACTOR_PREFIX, a).unwrap().is_none(), "嵌套 pom files-changed 必须先失效缓存");
        assert_eq!(diagnose_java_files(&pa, a, &c, &sub_file).unwrap().issues.len(), 1, "新增嵌套 pom 后缓存失效");
        assert!(scoped_get(REACTOR_PREFIX, a).unwrap().is_some());

        // 热缓存命中时不逐个读取 POM：磁盘变化但尚未收到事件时继续使用缓存集合。
        mock.add_file("pom.xml", "<project></project>");
        assert_eq!(diagnose_java_files(&pa, a, &c, &sub_file).unwrap().issues.len(), 1, "热缓存不得逐个读取 POM");
        pom_saved(a, "pom.xml");
        assert!(scoped_get(REACTOR_PREFIX, a).unwrap().is_none());
        assert!(diagnose_java_files(&pa, a, &c, &sub_file).unwrap().issues.is_empty(), "收到根 pom 事件后缓存失效");
        mock.add_file("pom.xml", "<project><modules><module>a</module></modules></project>");
        pom_changed(a, "pom.xml");
        assert_eq!(diagnose_java_files(&pa, a, &c, &sub_file).unwrap().issues.len(), 1);

        // 修改嵌套 pom 增加 deep：缓存失效后应识别 deep。
        mock.add_file("a/pom.xml", "<project><modules><module>sub</module><module>deep</module></modules></project>");
        pom_saved(a, "a/pom.xml");
        assert_eq!(diagnose_java_files(&pa, a, &c, &deep_file).unwrap().issues.len(), 1, "嵌套 pom 修改后缓存失效");
        // 修改根 pom 移除 a：缓存失效后 sub/deep 不再属于 reactor。
        mock.add_file("pom.xml", "<project></project>");
        pom_changed(a, "pom.xml");
        assert!(diagnose_java_files(&pa, a, &c, &sub_file).unwrap().issues.is_empty(), "根 pom 修改后缓存失效");
        assert!(diagnose_java_files(&pa, a, &c, &deep_file).unwrap().issues.is_empty());
        mock.add_file("pom.xml", "<project><modules><module>a</module></modules></project>");
        pom_saved(a, "pom.xml");
        assert_eq!(diagnose_java_files(&pa, a, &c, &sub_file).unwrap().issues.len(), 1);
        // 项目重开/关闭事件清理该项目的 reactor 缓存，不影响其他项目。
        events(&[Event::ProjectClosed(a.into())], &mock.invocation());
        assert!(scoped_get(REACTOR_PREFIX, a).unwrap().is_none(), "项目关闭应失效 reactor 缓存");
        // 配置变动失效（即使 pom 未变）。
        let mut changed = c.clone();
        changed.modules = vec![module("a"), module("a/sub")];
        save(a, &changed).unwrap();
        assert!(scoped_get(REACTOR_PREFIX, a).unwrap().is_none(), "保存配置应失效 reactor 缓存");
        let mut in_memory = changed.clone();
        in_memory.modules = vec![module("a")];
        let _ = diagnose_java_files(&pa, a, &in_memory, &sub_file).unwrap();
        let cache: ReactorCache = serde_json::from_str(&scoped_get(REACTOR_PREFIX, a).unwrap().unwrap()).unwrap();
        assert_eq!(cache.config_key, reactor_config_key(&in_memory), "配置签名变化必须重建缓存");

        // 手动检查始终取最新 pom，不沿用旧缓存。
        mock.add_file("pom.xml", "<project><modules><module>a</module></modules></project>");
        mock.add_file("a/pom.xml", "<project><modules><module>sub</module></modules></project>");
        assert!(diagnose_java_files(&pa, a, &c, &deep_file).unwrap().issues.is_empty(), "旧缓存中 deep 不在 reactor");
        mock.add_file("a/pom.xml", "<project><modules><module>sub</module><module>deep</module></modules></project>");
        let _ = check(&pa, a, &c).unwrap();
        let s = read(a).unwrap();
        assert!(s.compile_issues.iter().any(|i| i.module == "a/deep"), "手动检查必须读取最新嵌套 pom：{:?}", s.compile_issues);

        // 项目 B 使用独立缓存，不能复用 A 的 reactor 集合。
        mock.set_project_root(Some(b));
        let pb = mock.invocation().project().unwrap();
        mock.add_file("pom.xml", "<project><modules><module>a</module></modules></project>");
        mock.add_file("a/pom.xml", "<project></project>");
        let b_file = vec![format!("{b}/a/deep/src/main/java/demo/DEEP.java")];
        assert!(diagnose_java_files(&pb, b, &c, &b_file).unwrap().issues.is_empty(), "B 的 reactor 不含 a/deep");
        let cache_a: ReactorCache = serde_json::from_str(&scoped_get(REACTOR_PREFIX, a).unwrap().unwrap()).unwrap();
        let cache_b: ReactorCache = serde_json::from_str(&scoped_get(REACTOR_PREFIX, b).unwrap().unwrap()).unwrap();
        assert_ne!(cache_a.reactor, cache_b.reactor, "reactor 缓存必须按项目隔离");
        let s = read(a).unwrap();
        assert!(s.compile_issues.iter().any(|i| i.module == "a/deep"), "A 缓存读取不受 B 影响: {:?}", s.compile_issues);
    }

    #[test]
    fn bulk_distinct_file_events_skip_fingerprint_reads_force_one_maven_compile_and_keep_status() {
        let (mock, c) = debug_multimodule_mock();
        // 本用例只验证单文件快路径仍走原后台 javac 配置；显式禁用常驻路径以保持原有断言。
        mock.set_setting("javaPath", "\"Z:/missing-jdk/bin/java.exe\"");
        let p = mock.invocation().project().unwrap();
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.on_command("file.save", |_| Ok(None));
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine": "echo", "mode": "reload", "state": "restart_required", "pending_restart": true,
            "updated_at": 1700000000123u64, "class": "demo.App", "message": "Restart required"
        }).to_string());
        let app_id = host::start_run("app", &[], false).unwrap();
        persist("/project", &State { enabled: true, app_running: Some(app_id.clone()), ..Default::default() }).unwrap();
        let mut batch = Vec::new();
        for i in 0..1000 {
            batch.push(Event::FileSaved(format!("/project/app/src/main/java/demo/F{i:04}.java")));
        }
        batch.push(Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec![], modified: vec!["/project/.echo-agent/status.json".into()], removed: vec![], ..Default::default()
        }));
        reset_sync_java_reads();
        let started = std::time::Instant::now();
        events(&batch, &mock.invocation());
        let elapsed = started.elapsed();
        eprintln!("METRIC bulk_1000_distinct_events_ms={}", elapsed.as_millis());
        assert!(elapsed < std::time::Duration::from_millis(800), "1000 个不同文件事件应在读取界限内快速处理: {elapsed:?}");
        assert_eq!(sync_java_reads(), 0, "入队阶段不得逐个读取 1000 个 Java 源码");
        let s = read("/project").unwrap();
        assert_eq!(s.pending.len(), 1000, "超阈值必须全部入队，不能漏更新");
        assert!(s.fingerprints.is_empty(), "超阈值不得逐个读取源码指纹：{:?}", s.fingerprints.keys().take(5).collect::<Vec<_>>());
        assert!(s.force_maven_compile, "超阈值应强制合并为一次 Maven 增量编译");
        assert!(s.last_agent_restart_at.is_some(), "Agent 状态不能因批量文件丢失");
        assert!(mock.stopped_runs().is_empty(), "Agent 状态提示不得停止服务");
        assert_eq!(mock.configuration_runs().len(), 1, "Agent 状态提示不得创建新 run");
        mock.add_file("app/target/classes/demo/F0000.class", "cafe");
        let mut due = read("/project").unwrap();
        due.dirty_at = Some(now().saturating_sub(IDLE_MS));
        persist("/project", &due).unwrap();
        let timer = mock.fire_timer(&debounce_timer_id("/project")).unwrap();
        reset_sync_java_reads();
        let compile_started = std::time::Instant::now();
        events(&[timer], &mock.invocation());
        let compile_trigger_ms = compile_started.elapsed();
        eprintln!("METRIC bulk_1000_compile_trigger_ms={}", compile_trigger_ms.as_millis());
        assert!(compile_trigger_ms < std::time::Duration::from_millis(800), "触发批量编译不得逐个读取源码: {compile_trigger_ms:?}");
        assert_eq!(sync_java_reads(), 0, "触发编译阶段 capture_change_baseline 不得逐个读取 1000 个 Java 源码");
        let runs = mock.configuration_runs();
        assert_eq!(runs.last().map(|r| r.1.as_str()), Some("compile"), "大批量不同路径合并为一次 Maven 编译而非 javac 快路径: {runs:?}");
        let s = read("/project").unwrap();
        assert!(!s.force_maven_compile && s.pending.is_empty() && s.inflight_pending.len() == 1000);
        assert_eq!(s.unverified_java, Some(1000), "触发批量编译时应标记超过逐项核验上限");

        // 编译完成后回到正常单文件事件快路径（指纹读取 + javac 后台快编）。
        let compile_id = runs.last().unwrap().0.clone();
        reset_sync_java_reads();
        let exit_started = std::time::Instant::now();
        events(&[compile_ok_event(&compile_id)], &mock.invocation());
        let exit_ms = exit_started.elapsed();
        eprintln!("METRIC bulk_1000_compile_exit_ms={}", exit_ms.as_millis());
        assert!(exit_ms < std::time::Duration::from_millis(800), "批量编译退出不得逐个读取源码核验: {exit_ms:?}");
        assert_eq!(sync_java_reads(), 0, "编译退出阶段 diagnose_java_files 不得逐个读取 1000 个 Java 源码");
        let s = read("/project").unwrap();
        assert_eq!(s.unverified_java, Some(1000), "批量未逐项核验必须保留明确标记");
        assert_eq!(s.last_compile_ok, Some(false), "批量未逐项核验不得假报全量验证通过");
        assert!(s.inflight_pending.is_empty());
        assert!(!mock.timers().contains_key(&reload_timer_id("/project")), "批量未核验不得交接热重定义或触发自动重启");
        assert!(mock.stopped_runs().is_empty(), "批量未核验不得自动停服");
        let banner = ui_message_banner("/project");
        assert!(banner.contains("手动") && banner.contains("检查编译产物"), "{banner}");
        let single = "/project/app/src/main/java/demo/Single.java";
        mock.add_file("app/src/main/java/demo/Single.java", "package demo; class Single { int v = 1; }");
        events(&[Event::FileSaved(single.into())], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.pending.iter().any(|item| item == single), "普通单文件事件仍保留原始路径入队");
        assert!(!s.force_maven_compile && s.fingerprints.contains_key(&canonical_root(single)), "单文件仍走正常指纹读取");
        let mut due = s;
        due.dirty_at = Some(now().saturating_sub(IDLE_MS));
        persist("/project", &due).unwrap();
        let timer = mock.fire_timer(&debounce_timer_id("/project")).unwrap();
        events(&[timer], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.last().map(|r| r.1.as_str()), Some("javac"), "正常单文件快路径不能退化: {runs:?}");
        let _ = p;
    }

    #[test]
    fn bulk_compile_exit_skips_individual_reads_keeps_issues_and_late_updates_without_auto_restart() {
        let (mock, _c) = debug_multimodule_mock();
        let app_id = host::start_run("app", &[], false).unwrap();
        let existing = CompileIssue {
            module: "common".into(),
            classes: "common/target/classes".into(),
            reason: "classes 目录不存在".into(),
            stale_old: None,
            stale_new: None,
        };
        let late = "/project/app/src/main/java/demo/Late.java".to_owned();
        let inflight: BTreeSet<String> = (0..1000)
            .map(|i| format!("/project/app/src/main/java/demo/Batch{i:04}.java"))
            .collect();
        persist("/project", &State {
            enabled: true,
            running: Some("c1".into()),
            app_running: Some(app_id),
            inflight_active: true,
            inflight_pending: inflight,
            pending: BTreeSet::from([late.clone()]),
            compile_issues: vec![existing.clone()],
            ..Default::default()
        }).unwrap();
        reset_sync_java_reads();
        let started = std::time::Instant::now();
        events(&[Event::Other {
            kind: "run-exited".into(),
            data: serde_json::json!({"id":"c1","config":"compile","status":0,"killed":false}).to_string(),
        }], &mock.invocation());
        eprintln!("METRIC bulk_exit_with_old_issue_ms={}", started.elapsed().as_millis());
        assert!(started.elapsed() < std::time::Duration::from_millis(800));
        assert_eq!(sync_java_reads(), 0, "退出复检不得逐个读取超过 64 个 Java 源码");
        let s = read("/project").unwrap();
        assert_eq!(s.unverified_java, Some(1000));
        assert_eq!(s.compile_issues, vec![existing], "批量未核验必须保留旧异常");
        assert_eq!(s.last_compile_ok, Some(false), "批量未核验不得假报成功");
        assert!(s.pending.contains(&late), "编译期间新到更新不能静默丢失");
        assert!(s.inflight_pending.is_empty() && s.inflight_resources.is_empty() && !s.inflight_active);
        assert!(mock.stopped_runs().is_empty(), "批量未核验不能触发自动重启");
        assert!(!mock.timers().keys().any(|id| id.starts_with("echo-host-reload-")));
        let banner = ui_message_banner("/project");
        assert!(banner.contains("手动") && banner.contains("检查编译产物"), "{banner}");
        assert!(mock.status_items()["auto"].tooltip.as_deref().unwrap_or("").contains("请手动检查编译产物"));
    }

    #[test]
    fn sync_java_verification_threshold_skips_only_above_64_distinct_files() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        let mut c = crate::tests::config();
        c.modules = vec![module("app")];
        mock.add_dir("app/target/classes");
        let mut files = Vec::new();
        for i in 0..65 {
            let source = format!("app/src/main/java/demo/F{i:02}.java");
            let class = format!("app/target/classes/demo/F{i:02}.class");
            mock.add_file(&source, &format!("package demo; class F{i:02} {{}}"));
            mock.add_file(&class, "cafe");
            files.push(format!("/project/{source}"));
        }
        let p = mock.invocation().project().unwrap();
        reset_sync_java_reads();
        let diag64 = diagnose_java_files(&p, "/project", &c, &files[..64]).unwrap();
        assert!(diag64.unverified_files.is_none() && diag64.checked.len() == 64);
        assert_eq!(sync_java_reads(), 64, "64 个不同 Java 仍保留逐项核验");
        reset_sync_java_reads();
        let diag65 = diagnose_java_files(&p, "/project", &c, &files).unwrap();
        assert_eq!(diag65.unverified_files, Some(65));
        assert!(diag65.issues.is_empty() && diag65.checked.is_empty());
        assert_eq!(sync_java_reads(), 0, "超过 64 个不同 Java 不同步读取源码");
    }

    #[test]
    fn paused_bulk_distinct_events_do_not_read_fingerprints_or_enqueue_or_compile() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "events", "ide.commands", "process:mvn",
        ]);
        mock.add_project("/project");
        let c = crate::tests::config();
        save("/project", &c).unwrap();
        persist("/project", &State {
            enabled: false, manual_override: Some(false), ..Default::default()
        }).unwrap();
        let batch: Vec<Event> = (0..1000)
            .map(|i| Event::FileSaved(format!("/project/app/src/main/java/demo/P{i:04}.java")))
            .collect();
        let started = std::time::Instant::now();
        events(&batch, &mock.invocation());
        let elapsed = started.elapsed();
        eprintln!("METRIC paused_bulk_1000_distinct_events_ms={}", elapsed.as_millis());
        assert!(elapsed < std::time::Duration::from_millis(800), "{elapsed:?}");
        let s = read("/project").unwrap();
        assert!(!s.enabled);
        assert!(s.pending.is_empty() && s.pending_resources.is_empty() && s.fingerprints.is_empty());
        assert!(s.dirty_at.is_none() && !s.force_maven_compile);
        assert!(mock.configuration_runs().is_empty(), "暂停状态不得入队或启动编译");
    }

    #[test]
    fn first_relevant_java_change_with_running_service_prewarms_resident_compiler_during_debounce() {
        let (mock, _c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        persist("/project", &State {
            enabled: true,
            app_running: Some("app-1".into()),
            ..Default::default()
        }).unwrap();
        events(&[Event::FileSaved("/project/app/src/main/java/demo/Other.java".into())], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.enabled && s.dirty_at.is_some(), "进入防抖等待期间");
        assert!(s.running.is_none() && !s.compile_requested && !s.inflight_active);
        assert!(s.pending.iter().any(|p| p.ends_with("Other.java")));
        assert!(compiler::has_session("/project"), "首次真实 Java 变化应异步预启动常驻编译器");
        assert_eq!(compiler::pending_seq("/project"), None, "预热不得产生虚假请求序号/回执");
        assert_eq!(mock.timers().get(&compiler::poll_timer_id("/project")).copied(), Some(300_000), "复用同一轮询定时器做 5 分钟空闲释放");
        assert!(mock.configuration_runs().is_empty(), "预热不得启动宿主 run/编译任务");
        assert!(mock.process_runs().is_empty(), "预热异步执行，不阻塞事件回调");
        // 后续 Java 变化在会话已存在时直接跳过，不重复启动。
        mock.add_file("app/src/main/java/demo/Next.java", "package demo; public class Next { int v = 2; }");
        events(&[Event::FileSaved("/project/app/src/main/java/demo/Next.java".into())], &mock.invocation());
        assert!(compiler::has_session("/project"));
        assert_eq!(compiler::pending_seq("/project"), None);
        assert_eq!(mock.timers().get(&compiler::poll_timer_id("/project")).copied(), Some(300_000));
        compiler::release_now("/project");
    }

    #[test]
    fn prewarm_skips_xml_paused_irrelevant_and_immediate_compile_events() {
        let (mock, _c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        mock.add_file("app/src/main/resources/mapper/X.xml", r#"<mapper namespace="demo.X"/>"#);
        persist("/project", &State {
            enabled: true,
            app_running: Some("app-1".into()),
            ..Default::default()
        }).unwrap();
        // XML/资源变化进入防抖，但不得预启动 javac。
        events(&[Event::FileSaved("/project/app/src/main/resources/mapper/X.xml".into())], &mock.invocation());
        assert!(read("/project").unwrap().pending_resources.iter().any(|p| p.ends_with("X.xml")));
        assert!(!compiler::has_session("/project"), "XML 变化不得预启动 javac");
        // 无关路径过滤后不触发任何预启动。
        mock.add_file("other/src/main/java/demo/Other.java", "package demo; class Other {}");
        events(&[Event::FileSaved("/project/other/src/main/java/demo/Other.java".into())], &mock.invocation());
        assert!(!compiler::has_session("/project"));
        // 暂停状态即使相关 Java 变化也不预启动。
        mock.add_file("app/src/main/java/demo/Paused.java", "package demo; class Paused {}");
        let mut paused = read("/project").unwrap();
        paused.enabled = false;
        paused.manual_override = Some(false);
        persist("/project", &paused).unwrap();
        events(&[Event::FileSaved("/project/app/src/main/java/demo/Paused.java".into())], &mock.invocation());
        assert!(!compiler::has_session("/project"), "暂停状态不得预启动 javac");

        // 立即编译路径不得先走预热实例（这里回退 Maven，预热若误触发会留下会话）。
        let source = "app/src/main/java/demo/Other.java";
        mock.add_file(source, "package demo; public class Other { int v = 1; }");
        mock.on_command("file.save", |_| Ok(None));
        let p = mock.invocation().project().unwrap();
        let old_hash = fingerprint(&p, &format!("/project/{source}")).unwrap();
        mock.add_file(source, "package demo; public class Other { int v = 2; }");
        persist("/project", &State {
            enabled: true,
            app_running: Some("app-1".into()),
            fingerprints: BTreeMap::from([(path_key(&format!("/project/{source}")), old_hash)]),
            last_single_file: Some(path_key(&format!("/project/{source}"))),
            last_compile_started_at: Some(now().saturating_sub(SAME_FILE_FAST_MIN_GAP_MS + 50)),
            last_compile_ok: Some(true),
            ..Default::default()
        }).unwrap();
        events(&[Event::FileSaved(format!("/project/{source}"))], &mock.invocation());
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && s.dirty_at.is_none(), "立即编译应直接启动");
        assert!(!compiler::has_session("/project"), "立即编译不得先预启动 --warmup 实例");
        compiler::release_now("/project");
    }

    #[test]
    fn target_class_landing_reads_inflight_result_early_with_existing_validation() {
        let (mock, mut c) = debug_multimodule_mock();
        c.engine = "echo".into();
        save("/project", &c).unwrap();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        mock.add_file("app/target/classes/demo/Other.class", "cafe");
        mock.on_command("file.save", |_| Ok(None));
        let file = "/project/app/src/main/java/demo/Other.java".to_owned();
        let file_key = path_key(&file);
        let started_at = now().saturating_sub(500);
        persist("/project", &State {
            enabled: true,
            running: Some("javac-server:1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([file.clone()]),
            javac_files: vec![file],
            javac_module: Some("app".into()),
            javac_args: vec!["-m".into(), "jdk.compiler/com.sun.tools.javac.Main".into(), "@/project/.echo-agent/javac.argfile".into()],
            compile_started_at: Some(started_at),
            ..Default::default()
        }).unwrap();
        let argfile = "\n@@ECHO-JAVAC-RESULT@@ {\"seq\":1,\"exit\":0,\"javac_ms\":42,\"reused\":true}\n";
        let p = mock.invocation().project().unwrap();
        assert_eq!(compiler::submit(&p, "/project", "java", "/openidea/plugin-data/mock/files/echo-agent-good.jar", argfile, now()).unwrap(), 1);
        // 仅 class 落盘事件，不等 250ms 轮询定时器即读取结果并走原产物校验/结算。
        events(&[Event::FileSaved("/project/app/target/classes/demo/Other.class".into())], &mock.invocation());
        assert!(mock.configuration_runs().is_empty(), "常驻 javac 成功不得启动 Maven: {:?}", mock.configuration_runs());
        let s = read("/project").unwrap();
        assert_eq!(s.last_compile_ok, Some(true), "提前读取结果仍须经过 process_exited 产物校验");
        assert_eq!(s.last_compiler_diag.as_deref(), Some("实际 javac 42ms，复用文件管理器"));
        assert_eq!(s.last_single_file.as_deref(), Some(file_key.as_str()));
        assert!(s.running.is_none() && !s.inflight_active && compiler::pending_seq("/project").is_none());
        compiler::release_now("/project");
    }

    #[test]
    fn class_output_without_pending_request_skips_auto_state_read_and_write() {
        let (mock, _c) = debug_multimodule_mock();
        compiler::release_now("/project");
        let p = mock.invocation().project().unwrap();
        // 非法状态 JSON 一旦被读取就会报错；同时用哨兵值确认没有被写回覆盖。
        scoped_set(AUTO_PREFIX, "/project", "{sentinel-not-json").unwrap();
        let entries = vec![FileEventEntry {
            path: "/project/app/target/classes/demo/Other.class".into(),
            check_agent: true,
            delay_ms: SAVE_FAST_MS,
            reschedule_same: true,
            files_changed: false,
        }];
        let result = process_file_events(&entries, Some("/project"), Some(&p));
        assert!(result.is_ok(), "无在途请求的纯 class 事件不得读取状态: {result:?}");
        assert!(result.unwrap().is_empty());
        assert_eq!(
            scoped_get(AUTO_PREFIX, "/project").unwrap().as_deref(),
            Some("{sentinel-not-json"),
            "无在途请求的纯 class 事件不得写状态"
        );
        compiler::release_now("/project");
    }

    #[test]
    fn class_output_with_pending_request_skips_unchanged_persist_but_keeps_polling() {
        let (mock, c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        persist("/project", &State {
            enabled: true,
            running: Some("javac-server:1".into()),
            inflight_active: true,
            compile_started_at: Some(now()),
            ..Default::default()
        }).unwrap();
        let p = mock.invocation().project().unwrap();
        assert_eq!(compiler::submit(
            &p,
            "/project",
            "java",
            "/openidea/plugin-data/mock/files/echo-agent-good.jar",
            "\n",
            now(),
        ).unwrap(), 1);
        // 用带首尾空白的原始 JSON 作为哨兵：无变化时若仍 persist 会被重新序列化覆盖。
        let raw = scoped_get(AUTO_PREFIX, "/project").unwrap().unwrap();
        let spaced = format!("  {raw}\n");
        scoped_set(AUTO_PREFIX, "/project", &spaced).unwrap();
        let entries = vec![FileEventEntry {
            path: "/project/app/target/classes/demo/Other.class".into(),
            check_agent: true,
            delay_ms: SAVE_FAST_MS,
            reschedule_same: true,
            files_changed: false,
        }];
        let result = process_file_events(&entries, Some("/project"), Some(&p));
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(
            scoped_get(AUTO_PREFIX, "/project").unwrap().as_deref(),
            Some(spaced.as_str()),
            "有在途请求的纯 class 事件无状态变化时不得重写状态"
        );
        assert_eq!(compiler::pending_seq("/project"), Some(1), "无结果时保持原在途序号");
        let s = read("/project").unwrap();
        assert_eq!(s.running.as_deref(), Some("javac-server:1"));
        assert_eq!(s.last_compile_ok, None, "未完成不得提前成功");
        compiler::release_now("/project");
    }

    #[test]
    fn agent_status_change_early_poll_keeps_inflight_pending_timer_unchanged() {
        let (mock, c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        mock.add_file(".echo-agent/status.json", &serde_json::json!({
            "engine":"echo","mode":"reload","session":"agent-1","pid":"1234","state":"ready",
            "request_target":"","request_seq":0
        }).to_string());
        mock.on_command("file.save", |_| Ok(None));
        let file = "/project/app/src/main/java/demo/Other.java".to_owned();
        persist("/project", &State {
            enabled: true,
            running: Some("javac-server:1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([file.clone()]),
            javac_files: vec![file],
            javac_module: Some("app".into()),
            javac_args: vec!["-m".into(), "jdk.compiler/com.sun.tools.javac.Main".into(), "@/project/.echo-agent/javac.argfile".into()],
            compile_started_at: Some(now()),
            ..Default::default()
        }).unwrap();
        let p = mock.invocation().project().unwrap();
        assert_eq!(compiler::submit(&p, "/project", "java", "/openidea/plugin-data/mock/files/echo-agent-good.jar", "\n", now()).unwrap(), 1);
        let timer = compiler::poll_timer_id("/project");
        host::schedule(&timer, 777).unwrap();
        events(&[Event::FileSaved("/project/.echo-agent/status.json".into())], &mock.invocation());
        let s = read("/project").unwrap();
        assert_eq!(compiler::pending_seq("/project"), Some(1), "未完成请求保持原 seq");
        assert_eq!(s.running.as_deref(), Some("javac-server:1"));
        assert_eq!(s.last_compile_ok, None, "未完成不得提前成功");
        assert_eq!(mock.timers().get(&timer).copied(), Some(777), "未完成不得改写/推迟已有轮询定时器");
        compiler::release_now("/project");
    }

    #[test]
    fn early_target_class_result_still_rejects_stale_class_and_falls_back_once() {
        let (mock, c) = debug_multimodule_mock();
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/common/target/classes\n");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        let class_rel = "app/target/classes/demo/Other.class";
        mock.add_file(class_rel, "same-bytes");
        fast::set_test_modified(class_rel, Some(100));
        mock.on_command("file.save", |_| Ok(None));
        let file = "/project/app/src/main/java/demo/Other.java".to_owned();
        let baseline = vec![fast::TargetBaseline {
            class: class_rel.to_owned(),
            existed: true,
            modified: Some(100),
            content: None,
        }];
        persist("/project", &State {
            enabled: true,
            running: Some("javac-server:1".into()),
            inflight_active: true,
            inflight_pending: BTreeSet::from([file.clone()]),
            javac_files: vec![file.clone()],
            javac_module: Some("app".into()),
            javac_args: vec!["-m".into(), "jdk.compiler/com.sun.tools.javac.Main".into(), "@/project/.echo-agent/javac.argfile".into()],
            compile_baseline: baseline,
            compile_started_at: Some(now()),
            ..Default::default()
        }).unwrap();
        let argfile = "\n@@ECHO-JAVAC-RESULT@@ {\"seq\":1,\"exit\":0}\n";
        let p = mock.invocation().project().unwrap();
        assert_eq!(compiler::submit(&p, "/project", "java", "/openidea/plugin-data/mock/files/echo-agent-good.jar", argfile, now()).unwrap(), 1);
        events(&[Event::FileSaved("/project/app/target/classes/demo/Other.class".into())], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["compile"], "旧 class 未更新必须沿用原回退 Maven 流程");
        let s = read("/project").unwrap();
        assert!(s.running.is_some() && !s.running.as_deref().unwrap().starts_with("javac-server:"));
        assert_eq!(s.compile_baseline.len(), 1, "回退 Maven 仍需保留本轮编译前基线");
        compiler::release_now("/project");
    }

    #[test]
    fn echo_jbr_deps_completion_starts_app_with_authorized_hotswap_program() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "events",
            "process:mvn", "process:java", "process:hotswap-java",
        ]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><modules><module>app</module></modules></project>");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file("app/src/main/java/demo/DemoApplication.java", "package demo; @SpringBootApplication public class DemoApplication {}");
        mock.add_dir("app/target/classes");
        mock.add_file("app/target/classes/demo/DemoApplication.class", "cafe");
        // 现场：javaPath 与 hotswapJbr 同指 JBR17；process:java 只授权普通 JDK，hotswap-java 绑定该 JBR。
        mock.set_setting("javaPath", "\"C:/jbr-17/bin/java.exe\"");
        mock.set_setting("hotswapJbr", "\"C:/jbr-17/bin/java.exe\"");
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        c.launch = "maven-boot".into();
        c.pom = "app/pom.xml".into();
        c.jvm_args.clear();
        save("/project", &c).unwrap();
        let agent = crate::global_agent("/project", &c).unwrap();
        let entries = configs("/project", &c, &agent).unwrap();
        assert_eq!(entries.iter().find(|e| e.id == "app").unwrap().program, hotswap::PROGRAM);
        assert_eq!(entries.iter().find(|e| e.id == "javac").unwrap().program, hotswap::PROGRAM);
        mock.set_run_configurations(entries);
        let p = mock.invocation().project().unwrap();
        let msg = run_service(&p, "/project", &c).unwrap().unwrap();
        assert!(msg.contains("后台生成") || msg.contains("运行时依赖"), "{msg}");
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["deps"]);
        mock.add_file("app/target/echo-deps.cp", "/project/app/target/classes\n");
        let done_id = runs[0].0.clone();
        events(&[Event::Other {
            kind: "run-started".into(),
            data: serde_json::json!({"id":done_id,"config":"deps","debug":false}).to_string(),
        }], &mock.invocation());
        events(&[Event::Other {
            kind: "run-exited".into(),
            data: serde_json::json!({"id":done_id,"config":"deps","status":0,"killed":false}).to_string(),
        }], &mock.invocation());
        let runs = mock.configuration_runs();
        assert_eq!(runs.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["deps", "app"], "deps 完成后必须成功启动 app");
        let s = read("/project").unwrap();
        assert!(s.pending_run.is_some() && s.deps_running.is_none() && s.deps_start_after == false);
        assert_eq!(s.last_run_ok, None, "成功启动不得标记失败");
        let argfile = p.read_file(exploded::ARGFILE).unwrap();
        assert!(argfile.contains("/project/app/target/classes"), "{argfile}");
    }

    #[test]
    fn echo_jbr_resident_and_prewarm_use_authorized_hotswap_program() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "editor.read", "ide.commands", "events",
            "process:mvn", "process:hotswap-java",
        ]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><modules><module>app</module></modules></project>");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file("app/src/main/java/demo/DemoApplication.java", "package demo; @SpringBootApplication public class DemoApplication { public static void main(String[] a){} }");
        mock.add_file("app/src/main/java/demo/Other.java", "package demo; public class Other { int v = 1; }");
        mock.add_file("app/target/classes/demo/Other.class", "cafe");
        mock.add_dir("app/target/classes");
        mock.set_setting("javaPath", "\"C:/jbr-17/bin/java.exe\"");
        mock.set_setting("hotswapJbr", "\"C:/jbr-17/bin/java.exe\"");
        mock.set_setting("echoAgentJar", "\"/openidea/plugin-data/mock/files/echo-agent-good.jar\"");
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent-good.jar", "jar:dev/echo/agent/EchoCompiler.class");
        mock.on_command("file.save", |_| Ok(None));
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        c.launch = "maven-boot".into();
        c.pom = "app/pom.xml".into();
        c.jvm_args.clear();
        save("/project", &c).unwrap();
        explode_cache_ready(&mock, "/project", &c, "demo.DemoApplication", "/project/app/target/classes\n");
        let p = mock.invocation().project().unwrap();
        // 预热：未授权 process:java 与绝对路径，仅授权 process:hotswap-java 时仍能启动常驻进程。
        prewarm_resident_compiler(&p, "/project");
        assert!(compiler::has_session("/project"), "预热必须使用已授权的 hotswap-java 别名");
        compiler::release_now("/project");
        // 常驻提交：同一别名启动并进入常驻会话，不回退后台 javac。
        persist("/project", &State {
            enabled: true,
            dirty_at: Some(now()),
            pending: BTreeSet::from(["/project/app/src/main/java/demo/Other.java".to_owned()]),
            ..Default::default()
        }).unwrap();
        manual(&p, &c).unwrap();
        let s = read("/project").unwrap();
        assert!(s.running.as_deref().is_some_and(|id| id.starts_with("javac-server:")), "常驻 javac 必须使用 hotswap-java 别名: {:?}", s.running);
        assert!(mock.configuration_runs().is_empty(), "常驻路径不得回退宿主 javac 配置");
        compiler::release_now("/project");
    }

    #[test]
    fn no_owned_run_configuration_adds_program_specific_hint_and_keeps_original_error_in_log() {
        let mock = MockHost::install().with_capabilities(&["storage"]);
        let mut c = crate::tests::config();
        c.engine = "echo".into();
        let original = "not found: no owned run configuration with this id";
        let error = Error::NotFound(original.into());
        mock.set_setting("javaPath", "\"C:/jbr-17/bin/java.exe\"");
        mock.set_setting("hotswapJbr", "\"C:/jbr-17/bin/java.exe\"");
        let text = app_start_error("/project", &c, "依赖已生成但启动服务请求失败", &error);
        assert!(text.contains("依赖已生成但启动服务请求失败"), "{text}");
        assert!(text.contains("未找到运行配置。请刷新配置并检查 hotswap-java 授权。"), "JBR 别名提示不匹配: {text}");
        assert!(!text.contains(original), "UI 不应重复原英文错误: {text}");
        let logs = mock.logs();
        assert!(logs.iter().any(|(_, line)| line.contains(original)), "原错误必须保留在日志: {logs:?}");
        mock.set_setting("javaPath", "\"C:/Program Files/Java/jdk-17/bin/java.exe\"");
        mock.set_setting("hotswapJbr", "\"C:/Program Files/Java/jdk-17/bin/java.exe\"");
        let plain_java = app_start_error("/project", &c, "运行服务请求失败", &error);
        assert!(plain_java.contains("未找到运行配置。请刷新配置并检查 Java 授权。"), "普通 Java 提示不匹配: {plain_java}");
        assert!(!plain_java.contains("hotswap-java") && !plain_java.contains(original), "{plain_java}");
        let deps = deps_failure_text(Some(1), original);
        assert!(!deps.contains("hotswap-java") && !deps.contains("JBR") && !deps.contains("授权"), "Maven deps 失败不得提示 JBR: {deps}");
        assert!(!deps.contains(original), "deps UI 不应重复原英文错误: {deps}");
        assert!(mock.logs().iter().filter(|(_, line)| line.contains(original)).count() >= 2, "每次 no owned 原错误都应写入日志");
        let plain = app_start_error("/project", &c, "运行服务请求失败", &Error::Denied("process:java".into()));
        assert!(plain.contains("process:java") && !plain.contains("未找到运行配置"), "{plain}");
    }
}
