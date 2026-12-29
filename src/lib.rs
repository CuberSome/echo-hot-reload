use openidea_plugin::{host, register_plugin, Debugger, Error, ExecutionConfigurations, Invocation, OutputMode, PickItem, Plugin, PluginExecutionConfiguration, PluginLaunchConfiguration, PluginRunConfiguration, Project, RunConfigurations};
use openidea_plugin::views::{Body, View, ViewEvent, Views};
use serde::{Deserialize, Serialize};
mod abi;
mod auto;
mod compiler;
mod echo;
mod exploded;
mod fast;
mod hotswap;
mod redefined;

const CONFIG: &str = "project:";

/// 项目根目录的规范形式：统一使用 `/`、去掉扩展前缀与 `.` 段、折叠重复分隔符；
/// Windows 盘符/UNC 路径按大小写不敏感折叠（同一项目不同写法落到同一键）。
/// 只用于状态键、归属比较和路径匹配，不改写交给宿主的原始根路径。
pub(crate) fn canonical_root(root: &str) -> String {
    let mut s = root.trim().replace('\\', "/");
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("//?/unc/") {
        s = format!("//{}", &s[8..]);
    } else if lower.starts_with("//?/") || lower.starts_with("//./") {
        s = s[4..].to_owned();
    }
    let drive = s.len() >= 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':';
    let unc = s.starts_with("//");
    let windows = drive || unc;
    let (prefix, rest) = if drive {
        (format!("{}:/", (s.as_bytes()[0] as char).to_ascii_lowercase()), &s[2..])
    } else if unc {
        ("//".to_owned(), &s[2..])
    } else if s.starts_with('/') {
        ("/".to_owned(), &s[..])
    } else {
        (String::new(), &s[..])
    };
    let parts = rest.split('/').filter(|seg| !seg.is_empty() && *seg != ".");
    let joined = parts.collect::<Vec<_>>().join("/");
    let mut out = format!("{prefix}{joined}");
    if windows {
        out = out.to_ascii_lowercase();
    }
    if out.is_empty() {
        if root.trim().is_empty() { String::new() } else { "/".to_owned() }
    } else {
        out
    }
}

/// 按路径所属平台语义判断是否 Windows/UNC 路径（比较时忽略大小写，操作时保留原始拼写）。
pub(crate) fn windows_fs(path: &str) -> bool {
    let p = path.trim().replace('\\', "/");
    let b = p.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/')
        || p.starts_with("//")
}

fn stable_hash128(text: &str) -> (u64, u64) {
    // 两路不同种子的 FNV-1a，避免单 64 位哈希碰撞；只在超长根路径使用键哈希。
    let hash = |seed: u64| {
        let mut h = seed;
        for b in text.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    };
    (hash(0xcbf29ce484222325), hash(0x84222325cbf29ce4))
}

/// 单个存储键最多 256 字节；普通长度保留完整规范根（兼容旧键），超长时用 128 位哈希。
fn root_suffix(root: &str) -> String {
    let canonical = canonical_root(root);
    if canonical.len() <= 200 {
        canonical
    } else {
        let (a, b) = stable_hash128(&canonical);
        format!("#{a:016x}{b:016x}")
    }
}

pub(crate) fn scoped_key(prefix: &str, root: &str) -> String {
    format!("{prefix}{}", root_suffix(root))
}

fn legacy_normalize(root: &str) -> String {
    root.replace('\\', "/")
        .trim_start_matches("//?/")
        .trim_end_matches('/')
        .to_owned()
}

fn legacy_key_match(prefix: &str, root: &str, key: &str) -> bool {
    let Some(suffix) = key.strip_prefix(prefix) else { return false; };
    if suffix.starts_with('#') { return false; }
    canonical_root(suffix) == canonical_root(root)
}

fn find_legacy_key(prefix: &str, root: &str) -> Option<String> {
    let legacy_key = format!("{prefix}{}", legacy_normalize(root));
    if canonical_root(&legacy_normalize(root)) == canonical_root(root) {
        // 旧键存在与否由调用方读取；优先精确旧写法，再扫描同前缀兼容大小写/斜杠差异。
        if host::storage::get(&legacy_key).ok().flatten().is_some() {
            return Some(legacy_key);
        }
    }
    let keys = host::storage::keys(prefix).ok()?;
    keys.into_iter().find(|key| legacy_key_match(prefix, root, key))
}

pub(crate) fn scoped_get(prefix: &str, root: &str) -> Result<Option<String>, Error> {
    let key = scoped_key(prefix, root);
    if let Some(value) = host::storage::get(&key)? {
        return Ok(Some(value));
    }
    if let Some(old) = find_legacy_key(prefix, root) {
        return host::storage::get(&old);
    }
    Ok(None)
}

pub(crate) fn scoped_set(prefix: &str, root: &str, value: &str) -> Result<(), Error> {
    host::storage::set(&scoped_key(prefix, root), value)
}

pub(crate) fn scoped_delete(prefix: &str, root: &str) -> Result<(), Error> {
    host::storage::delete(&scoped_key(prefix, root))?;
    if let Some(old) = find_legacy_key(prefix, root) {
        let _ = host::storage::delete(&old);
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Module {
    path: String,
    #[serde(default = "module_enabled_default")]
    enabled: bool,
    classes: Vec<String>,
    resources: Vec<String>,
    rebel_file: String,
}

fn module_enabled_default() -> bool { true }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default = "legacy_engine")]
    engine: String,
    enabled: bool,
    // "maven-boot" adds the Agent to Spring Boot's forked JVM; "java" uses direct argv.
    launch: String,
    pom: String,
    // Spring profile 名。插件只注入 -Dspring.profiles.active，其余配置全部交给 Spring 自己解析。
    // 空字符串表示不注入（沿用 jar 内 application.yaml 的 spring.profiles.active）。
    #[serde(default)]
    profile: String,
    // "auto" 跟随 Maven 面板，其次回退到 POM 的 activeByDefault；"manual" 使用上面的 profile。
    // None 只出现在 0.6.6 及更早配置：load 时按旧值来源迁移，避免把用户手写的 profile 当自动配置覆盖。
    #[serde(default)]
    profile_mode: Option<String>,
    java_args: Vec<String>,
    jvm_args: Vec<String>,
    app_args: Vec<String>,
    build_tool: String,
    compile_args: Vec<String>,
    modules: Vec<Module>,
}

fn legacy_engine() -> String { "jrebel".into() }
fn auto_profile_mode() -> Option<String> { Some("auto".into()) }

fn windows_style(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || path.starts_with("\\\\") || path.contains('\\')
}

fn sdk_java_path(sdk: &openidea_plugin::SdkInfo, root: &str) -> Option<String> {
    let path = sdk.path.trim().replace('\\', "/");
    let home = sdk.home.as_deref().map(|h| h.trim().replace('\\', "/")).filter(|h| !h.is_empty()).unwrap_or_else(|| path.clone());
    if home.is_empty() { return None; }
    let lower = path.to_ascii_lowercase();
    if lower.ends_with("/bin/java") || lower.ends_with("/bin/java.exe") { return Some(path); }
    let exe = if windows_style(&home) || windows_style(root) { "java.exe" } else { "java" };
    Some(format!("{}/bin/{exe}", home.trim_end_matches('/')))
}

/// 留空 javaPath 时自动采用 OpenIDEA 为项目绑定的 JDK；宿主未授权 build.read 或没有 SDK 时回落到 PATH。
fn discovered_java(root: &str) -> Option<String> {
    let p = project_for_root(root)?;
    let sdks = p.sdks(Some("jdk")).ok()?;
    let chosen = sdks.iter().find(|sdk| sdk.active).or_else(|| sdks.first())?;
    sdk_java_path(chosen, root)
}

fn is_jbr_java(java: &str) -> bool {
    let norm = java.trim().replace('\\', "/");
    if let Some(bin_pos) = norm.rfind("/bin/") {
        let release = format!("{}/release", &norm[..bin_pos]);
        if let Ok(text) = host::fs::read_file(&release) {
            return text.contains("JetBrains") || text.contains("JBR-") || text.to_ascii_lowercase().contains("dcevm");
        }
    }
    let lower = norm.to_ascii_lowercase();
    lower.contains("jbr") || lower.contains("dcevm")
}

fn java_program(root: &str) -> String {
    let configured = host::setting_string("javaPath").unwrap_or_default().trim().replace('\\', "/");
    if !configured.is_empty() { return configured; }
    discovered_java(root).unwrap_or_else(|| "java".into())
}

/// 面向宿主的程序名：实际 java 与有效 hotswapJbr 规范化一致且确认为 JBR 时，
/// 使用已授权的 process:hotswap-java（绑定该 JBR），避免宿主按未授权的绝对路径报无运行配置。
/// 实际路径仍由 java_program 保留，供 JBR 检测与依赖缓存使用。
pub(crate) fn host_program(root: &str) -> String {
    let java = java_program(root);
    if !is_jbr_java(&java) { return java; }
    let Ok(jbr) = hotswap::java_program() else { return java; };
    if canonical_root(&java) == canonical_root(&jbr) {
        hotswap::PROGRAM.to_owned()
    } else {
        java
    }
}

// 引擎是否已经具备可启动条件（只校验设置，不访问项目文件）。
fn engine_ready(root: &str, engine: &str) -> Result<(), Error> {
    match engine {
        "hotswap" => { let java = hotswap::java_program()?; hotswap::agent_jar(&java).map(|_| ()) }
        // debug 引擎同样通过 Echo Agent 刷新 Spring，因此也需要 echoAgentJar。
        "echo" | "debug" => echo::agent_arg(root).map(|_| ()),
        "jrebel" => agent_arg(&host::setting_string("agentLibrary").unwrap_or_default()).map(|_| ()),
        other => Err(format!("未知引擎 {other}").into()),
    }
}

// 引擎选择顺序：设置里选的引擎 → echo（按版本释放内嵌 Agent）→ debug → hotswap → jrebel（可选旧引擎）。
// 设置里选的引擎暂不可用时继续找下一个可用引擎；全部不可用才报错并指向设置入口。
fn new_engine_for(root: &str) -> Result<String, Error> {
    let chosen = host::setting_string("engine").unwrap_or_default().trim().to_ascii_lowercase();
    if !chosen.is_empty() && !matches!(chosen.as_str(), "echo" | "hotswap" | "debug" | "jrebel") {
        return Err(format!("Settings 中的引擎 \"{chosen}\" 无效：可选 hotswap / echo / debug / jrebel，留空则自动选择").into());
    }
    let mut chosen_error: Option<String> = None;
    if !chosen.is_empty() {
        match engine_ready(root, &chosen) {
            Ok(()) => return Ok(chosen),
            Err(e) => chosen_error = Some(format!("当前配置的引擎 {chosen} 尚不可用：{e}。")),
        }
    }
    for engine in ["echo", "debug", "hotswap", "jrebel"] {
        if engine == chosen { continue; }
        if engine_ready(root, engine).is_ok() { return Ok(engine.to_owned()); }
    }
    let prefix = chosen_error.unwrap_or_default();
            Err(format!("{prefix}还没有可用的热更新引擎。请打开 Settings > Plugins > Echo Hot Reload 保持 echoAgentJar 留空使用内置 Agent，或配置 hotswapJbr / agentLibrary 后重试。").into())
}

#[cfg(test)]
fn new_engine() -> Result<String, Error> {
    new_engine_for("")
}

fn relative(path: &str) -> Result<String, Error> {
    let path = path.replace('\\', "/");
    if path.starts_with('/') || path.contains(':') || path.chars().any(char::is_control)
        || path.split('/').any(|s| s == "..") {
        return Err("路径必须位于项目内，不能包含 .. 或盘符".into());
    }
    Ok(path.split('/').filter(|s| !s.is_empty() && *s != ".").collect::<Vec<_>>().join("/"))
}

fn join(a: &str, b: &str) -> String {
    format!("{}/{}", a.trim_end_matches('/'), b.trim_start_matches('/')).trim_end_matches('/').to_owned()
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        .replace('"', "&quot;").replace('\'', "&apos;")
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

fn agent_arg(path: &str) -> Result<String, Error> {
    let p = path.trim().replace('\\', "/");
    let b = p.as_bytes();
    let absolute = p.starts_with('/') || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/');
    if !absolute || p.contains('"') || p.chars().any(char::is_control) {
        return Err("请设置 Agent 的绝对路径（.jar / .dll / .so / .dylib）".into());
    }
    // 打包成 jar 的 Agent 走 -javaagent（JRebel 6+ 本体的实际形态），native 库才走 -agentpath。
    if p.ends_with(".jar") { return Ok(format!("-javaagent:{p}")); }
    if p.ends_with(".dll") || p.ends_with(".so") || p.ends_with(".dylib") {
        return Ok(format!("-agentpath:{p}"));
    }
    Err("Agent 必须是 .jar（-javaagent）或 .dll / .so / .dylib（-agentpath）".into())
}

fn validate(c: &Config) -> Result<(), Error> {
    if !matches!(c.engine.as_str(), "echo" | "hotswap" | "debug" | "jrebel") { return Err("engine 必须为 echo、hotswap、debug 或 jrebel".into()); }
    if let Some(mode) = c.profile_mode.as_deref() && !matches!(mode, "auto" | "manual") {
        return Err("profile_mode 必须为 auto（跟随 Maven 面板）或 manual（手动指定）".into());
    }
    if c.profile_mode.as_deref() == Some("manual") && !c.profile.trim().is_empty() && manual_profile(&c.profile).is_err()
        && !c.profile.contains('@') && !c.profile.contains("${") {
        return Err("手动 Spring Profile 只能填写一个名称，仅允许字母、数字、下划线、短横线和点；自动跟随请使用「切换 Profile」".into());
    }
    if !matches!(c.launch.as_str(), "maven-boot" | "java") || !matches!(c.build_tool.as_str(), "mvn" | "gradle") {
        return Err("launch 必须为 maven-boot 或 java；build_tool 必须为 mvn 或 gradle".into());
    }
    if c.modules.is_empty() || !c.modules.iter().any(|m| m.enabled) || c.compile_args.is_empty() || (c.launch == "java" && c.java_args.is_empty()) {
        return Err("至少启用一个模块，并填写编译参数和 Java 启动参数".into());
    }
    if relative(&c.pom)?.is_empty() { return Err("pom 路径不能为空".into()); }
    for m in &c.modules {
        relative(&m.path)?;
        if m.classes.is_empty() || relative(&m.rebel_file)?.is_empty() || !m.rebel_file.ends_with("rebel.xml") {
            return Err("模块需要 classes 和以 rebel.xml 结尾的 rebel_file".into());
        }
        for p in m.classes.iter().chain(&m.resources) {
            if relative(p)?.is_empty() { return Err("classes/resources 路径不能为空".into()); }
        }
    }
    for a in c.java_args.iter().chain(&c.jvm_args).chain(&c.app_args).chain(&c.compile_args) {
        if a.contains('\0') { return Err("参数不能包含 NUL".into()); }
    }
    if c.jvm_args.iter().chain(&c.java_args).any(|a| a.starts_with("-agentpath:") || a.starts_with("-javaagent:")) {
        return Err("Agent 参数由插件添加，请勿重复填写".into());
    }
    Ok(())
}

fn rebel(root: &str, m: &Module) -> Result<String, Error> {
    let base = join(&root.replace('\\', "/"), &relative(&m.path)?);
    let mut s = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<application xmlns=\"http://www.zeroturnaround.com\">\n  <classpath>\n");
    if m.enabled {
        for p in m.classes.iter().chain(&m.resources) {
            s.push_str(&format!("    <dir name=\"{}\"/>\n", xml(&join(&base, &relative(p)?))));
        }
    }
    s.push_str("  </classpath>\n</application>\n");
    Ok(s)
}

fn write_backed_up(p: &Project, path: &str, text: &str) -> Result<(), Error> {
    if p.exists(path)? {
        let old = p.read_file(path)?;
        if old == text { return Ok(()); }
        // 固定单个备份位并覆盖写：早期版本用递增编号，会在 src/main/resources 里
        // 堆出 rebel.xml.jrebel-backup-1..N 并被一起打进 jar。
        let backup = format!("{path}.jrebel-backup");
        p.write_file(&backup, &old)?;
    }
    p.write_file(path, text)
}

fn generate(p: &Project, c: &Config) -> Result<(), Error> {
    validate(c)?;
    if c.engine == "echo" || c.engine == "debug" { return echo::generate(p, c); }
    if c.engine == "hotswap" { return hotswap::generate(p, c); }
    let root = p.root()?;
    // Prepare every mapping before changing files. Host also enforces symlink containment.
    let files: Vec<_> = c.modules.iter().map(|m| Ok((join(&relative(&m.path)?, &relative(&m.rebel_file)?).trim_start_matches('/').to_owned(), rebel(&root, m)?)))
        .collect::<Result<_, Error>>()?;
    for (path, text) in files { write_backed_up(p, &path, &text)?; }
    Ok(())
}

fn load(root: &str) -> Result<Option<Config>, Error> {
    let Some(raw) = scoped_get(CONFIG, root)? else { return Ok(None); };
    let mut c: Config = serde_json::from_str(&raw).map_err(|e| Error::Failed(format!("项目配置 JSON 无效: {e}")))?;
    // 旧配置可能把 Maven 资源占位符原样存进 profile。加载时修正并落盘，
    // 避免宿主缓存的运行配置继续生成 `-Dspring.profiles.active=@profiles.active@`。
    if repair_profile(root, &mut c) {
        if let Err(e) = save(root, &c) {
            host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 保存已校正的 Spring profile 失败: {e}"));
        }
    }
    Ok(Some(c))
}

#[cfg(test)]
fn project_key(root: &str) -> String {
    scoped_key(CONFIG, root)
}

fn save(root: &str, c: &Config) -> Result<(), Error> {
    scoped_set(CONFIG, root, &serde_json::to_string(c).map_err(|e| e.to_string())?)?;
    auto::invalidate_reactor_cache(root);
    fast::invalidate(root);
    Ok(())
}

// 最近一次控制台操作的反馈。存在插件 storage 里而不是只发通知：
// 宿主通知会很快消失，失败原因必须留在面板上让用户看到并据此修改设置。
fn set_ui_message(root: &str, level: &str, text: &str) {
    let value = serde_json::json!({ "level": level, "text": text }).to_string();
    if let Err(e) = scoped_set("ui:", root, &value) {
        host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: 保存界面反馈失败: {e}"));
    }
}

fn clear_ui_message(root: &str) {
    let _ = scoped_delete("ui:", root);
}

#[cfg(test)]
fn ui_message_banner(root: &str) -> String {
    ui_message_banner_except(root, "")
}

fn ui_message_banner_except(root: &str, duplicate_text: &str) -> String {
    let Ok(Some(raw)) = scoped_get("ui:", root) else { return String::new(); };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else { return String::new(); };
    let text = value.get("text").and_then(|v| v.as_str()).unwrap_or("");
    if text.is_empty() { return String::new(); }
    if text == duplicate_text { return String::new(); }
    // 新版 Agent 已生效后，旧的“请重载插件并重启服务”等待提示不再残留。
    if text.contains("请重载插件并重启服务") && redefined::new_agent_effective(root) {
        return String::new();
    }
    let class = if value.get("level").and_then(|v| v.as_str()) == Some("error") { "notice error" } else { "notice" };
    let action = if class == "notice error" {
        ui_action_for(text).map(|(id, label)| format!("<button type=\"button\" class=\"secondary notice-action\" data-action=\"{id}\">{label}</button>")).unwrap_or_default()
    } else {
        String::new()
    };
    format!("<div class=\"{class}\" role=\"status\"><span>{}</span>{action}</div>", html_escape(text))
}

// 返回需要放在应用 JVM 参数最前面的 Agent 参数；HotswapAgent 需要多个前缀参数，其余引擎只有一个。
fn global_agent(root: &str, c: &Config) -> Result<Vec<String>, Error> {
    if c.engine == "echo" || c.engine == "debug" { Ok(vec![echo::agent_arg(root)?]) }
    else if c.engine == "hotswap" { hotswap::jvm_args(root, c) }
    else { Ok(vec![agent_arg(&host::setting_string("agentLibrary").unwrap_or_default())?]) }
}

// Spring Boot's JVM argument parser receives this string after process argv parsing.
fn jvm_words(args: &[String]) -> Result<String, Error> {
    if args.iter().any(|a| a.contains('"') || a.chars().any(char::is_control)) {
        return Err("Maven JVM 参数暂不支持内嵌双引号或控制字符，请使用直接 Java 启动".into());
    }
    Ok(args.iter().map(|a| format!("\"{a}\"")).collect::<Vec<_>>().join(" "))
}

// Windows 上 mvn / gradle 是 .cmd / .bat，CreateProcess 必须先经 cmd.exe 转发整条命令行，
// 而 cmd.exe 的硬上限是 8191 字符；超过就是 CreateProcess error=206（文件名或扩展名太长）。
// 留 1200 余量给 cmd.exe 包装与环境变量展开。java.exe 这类真实可执行文件不走 cmd，
// 由 CreateProcess 直接接收，上限约 32767。
const SHELL_ARGV_LIMIT: usize = 7000;
const DIRECT_ARGV_LIMIT: usize = 32000;

fn routes_through_cmd(program: &str) -> bool {
    let p = program.to_ascii_lowercase();
    if p.ends_with(".exe") { return false; }
    if p.ends_with(".cmd") || p.ends_with(".bat") { return true; }
    // 裸名（"mvn" / "gradle"）在 Windows 上会被解析成 .cmd / .bat。
    !p.contains('/') && !p.contains('\\')
}

fn argv_len(program: &str, args: &[String]) -> usize {
    program.len() + args.iter().map(|a| a.len() + 3).sum::<usize>()
}

fn check_argv(program: &str, args: &[String], jvm_hint: usize, limit: usize) -> Result<(), Error> {
    let total = argv_len(program, args);
    if total <= limit { return Ok(()); }
    let advice = if routes_through_cmd(program) && limit <= SHELL_ARGV_LIMIT {
        " 该程序在 Windows 上是批处理脚本，必须经 cmd.exe 转发整条命令行，硬上限 8191，这正是 CreateProcess error=206。\
         修法二选一：① 把项目配置的 launch 改成 \"java\"（java.exe 不经 cmd.exe，上限约 32767）；\
         ② 精简 jvm_args，尤其不要把整条 classpath 塞进 jvmArguments。"
    } else {
        " 请精简启动参数；Agent 路径过长时改放到更短的路径下。"
    };
    Err(format!("启动命令行共 {total} 字符，超过上限 {limit}（其中 JVM 参数段约 {jvm_hint} 字符）。{advice}").into())
}

// `spring-boot:run` 会 fork 一个 java 进程并把整条 classpath 展开进命令行。
// 实测 yudao-server：364 个依赖、classpath 41,439 字符，超过 CreateProcess 的 32,767 硬上限，
// 而 JDK 8 没有 @argfile 可以把 classpath 挪到文件里 —— 结果必然是 error=206。
// `java -jar` 的 classpath 在 fat jar 内部，命令行只剩一百多字符，从根上避开这个上限。
fn xml_tag_text(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    let value = text[start..end].trim();
    (!value.is_empty()).then(|| value.to_owned())
}

// 从模块 pom 推导可执行 jar 名：Spring Boot 默认 `<artifactId>.jar`，
// 普通 Maven 默认 `<artifactId>-<version>.jar`，显式 finalName 优先。
fn fat_jar_names(pom: &str, app: &str) -> Vec<String> {
    let after_parent = pom.split("</parent>").last().unwrap_or(pom);
    let artifact = xml_tag_text(after_parent, "artifactId");
    let parent = pom.split("<parent>").nth(1).and_then(|s| s.split("</parent>").next()).unwrap_or("");
    let version = xml_tag_text(after_parent, "version").or_else(|| xml_tag_text(parent, "version"));
    let mut names: Vec<String> = Vec::new();
    // 顺序按 Maven 实际产出优先级：finalName → artifactId-version → artifactId → 模块目录名。
    if let Some(final_name) = xml_tag_text(pom, "finalName") {
        let mut resolved = final_name;
        if let Some(a) = &artifact { resolved = resolved.replace("${project.artifactId}", a); }
        if let Some(v) = &version { resolved = resolved.replace("${project.version}", v); }
        if !resolved.contains("${") {
            names.push(if resolved.ends_with(".jar") { resolved } else { format!("{resolved}.jar") });
        }
    }
    if let Some(a) = artifact {
        if let Some(v) = version { names.push(format!("{a}-{v}.jar")); }
        names.push(format!("{a}.jar"));
    }
    let dir_name = app.trim_end_matches('/').rsplit('/').next().unwrap_or(app);
    if !dir_name.is_empty() { names.push(format!("{dir_name}.jar")); }
    let mut unique = Vec::new();
    for name in names {
        if !unique.contains(&name) { unique.push(name); }
    }
    unique
}

fn find_fat_jar(p: &Project, app: &str, _root: &str) -> Option<String> {
    let dir = if app.is_empty() { "target".to_owned() } else { format!("{app}/target") };
    let pom_path = if app.is_empty() { "pom.xml".to_owned() } else { format!("{app}/pom.xml") };
    let pom = p.read_file(&pom_path).unwrap_or_default();
    // 不能用 find_files：它按设计跳过 ignored 文件，而 target/ 通常在 .gitignore 里，
    // 结果真实项目永远找不到已打好的 fat jar（单测的 mock 没模拟 ignores，所以曾漏检）。
    // exists 明确包含 ignored 文件，逐个探测 pom 推导出的候选名即可。
    for name in fat_jar_names(&pom, app) {
        let rel = format!("{dir}/{name}");
        let Ok(rel) = relative(&rel) else { continue; };
        if p.exists(&rel).unwrap_or(false) { return Some(rel); }
    }
    None
}

/// 尚无 jar 时按 POM 推导 Maven package 的预期目标，保证首次启动路径与打包后校验路径一致。
fn expected_fat_jar(p: &Project, app: &str) -> Option<String> {
    let dir = if app.is_empty() { "target".to_owned() } else { format!("{app}/target") };
    let pom_path = if app.is_empty() { "pom.xml".to_owned() } else { format!("{app}/pom.xml") };
    let pom = p.read_file(&pom_path).ok()?;
    fat_jar_names(&pom, app).into_iter()
        .filter(|name| !name.contains("${"))
        .find_map(|name| relative(&format!("{dir}/{name}")).ok())
}

fn debug_launch_jar(p: &Project, app: &str) -> Option<String> {
    find_fat_jar(p, app, "").or_else(|| expected_fat_jar(p, app))
}

// debug 引擎启动时重新定位工程已打好的 fat jar（打包完成后无需重启 IDE，重新展开运行配置即可看到）。
fn project_for_root(root: &str) -> Option<Project> {
    let want = canonical_root(root);
    if let Some(p) = host::invoking_project() {
        if p.root().map(|r| canonical_root(&r) == want).unwrap_or(false) {
            return Some(p);
        }
    }
    match host::project_of(root) {
        Some(p) => Some(p),
        None => host::projects().ok()?.into_iter().find(|p| {
            p.root().map(|r| canonical_root(&r) == want).unwrap_or(false)
        }),
    }
}

fn debug_expected_or_existing_jar(root: &str, app: &str) -> Option<String> {
    let p = project_for_root(root)?;
    debug_launch_jar(&p, app)
}

// 插件只认两件事实：有哪些 profile 文件、application.yaml 里 spring.profiles.active 是什么。
// 连接参数（Redis/MySQL/端口…）一律不解析 —— 那是 Spring 运行时自己完成的，插件复刻一份
// 必然在 relaxed binding / 占位符 / multi-document / config import 上和 Spring 分叉。
fn spring_profiles(p: &Project, app: &str) -> (String, Vec<String>) {
    let base = if app.is_empty() { "src/main/resources".to_owned() } else { format!("{app}/src/main/resources") };
    let Ok(dir) = relative(&base) else { return (String::new(), Vec::new()) };
    let mut names: Vec<String> = Vec::new();
    let mut main_yaml: Option<String> = None;
    for pattern in [format!("{dir}/application*.yaml"), format!("{dir}/application*.yml")] {
        let Ok(files) = p.find_files(&pattern, 100) else { continue };
        for path in files {
            let path = path.replace('\\', "/");
            let name = path.rsplit('/').next().unwrap_or("");
            let Some(stem) = name.strip_suffix(".yaml").or_else(|| name.strip_suffix(".yml")) else { continue };
            if stem == "application" {
                main_yaml.get_or_insert(path);
            } else if let Some(rest) = stem.strip_prefix("application-") {
                if !rest.is_empty() { names.push(rest.to_owned()); }
            }
        }
    }
    names.sort();
    names.dedup();
    let active = main_yaml.as_deref().and_then(|f| p.read_file(f).ok()).and_then(|t| active_profile(&t)).unwrap_or_default();
    (active, names)
}

// 逐行扫描取 spring.profiles.active：不引入 yaml 依赖，只覆盖实际会出现的几种写法
// （`active: pro`、`active: [a, b]`、`active: "pro"`、`active: ${X:pro}`）。
fn active_profile(text: &str) -> Option<String> {
    let mut in_profiles = false;
    let mut indent0 = 0usize;
    for line in text.lines() {
        let body = line.split('#').next().unwrap_or("");
        let trimmed = body.trim();
        if trimmed.is_empty() { continue; }
        let indent = body.len() - body.trim_start().len();
        if let Some(idx) = trimmed.find("profiles.active:") {
            return first_profile(&trimmed[idx + "profiles.active:".len()..]);
        }
        if in_profiles && indent <= indent0 { in_profiles = false; }
        if trimmed == "profiles:" {
            in_profiles = true;
            indent0 = indent;
            continue;
        }
        if let Some(v) = trimmed.strip_prefix("active:") {
            if in_profiles { return first_profile(v); }
        }
    }
    None
}

fn first_profile(raw: &str) -> Option<String> {
    let v = raw.trim();
    let v = v.strip_prefix('[').unwrap_or(v);
    let v = v.split([',', ']']).next().unwrap_or(v).trim();
    let v = v.trim_matches('"').trim_matches('\'').trim();
    let v = match v.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        // 没有默认值的环境占位符在离线解析时不可知，不能把变量名当 profile。
        Some(inner) => match inner.rsplit_once(':') {
            Some((_, default)) => default.trim(),
            None => return None,
        },
        None => v,
    };
    let v = v.trim();
    if v.is_empty() || v.contains(char::is_whitespace) || v.contains('@') || v.contains("${") {
        None
    } else {
        Some(v.to_owned())
    }
}

fn without_xml_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start + 4..].find("-->") else { break; };
        rest = &rest[start + 4 + end + 3..];
    }
    out.push_str(rest);
    out
}

fn xml_block<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)?;
    Some(&text[start..start + end])
}

// 只取 Maven 明确标成 activeByDefault 的本地 profile。配置文件里选了别的激活方式
// （-P、settings.xml、环境变量）时插件不猜，返回 None 让其他层决定。
fn default_profile_in_pom(text: &str) -> Option<String> {
    let text = without_xml_comments(text);
    let mut rest = xml_block(&text, "profiles")?;
    let close = "</profile>";
    while let Some(start) = rest.find("<profile>") {
        let after = &rest[start + "<profile>".len()..];
        let end = after.find(close)?;
        let block = &after[..end];
        let active = xml_block(block, "activation")
            .and_then(|a| xml_tag_text(a, "activeByDefault"))
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        if active {
            if let Some(value) = xml_block(block, "properties")
                .and_then(|p| xml_tag_text(p, "profiles.active"))
                .and_then(|v| first_profile(&v))
            {
                return Some(value);
            }
            if let Some(id) = xml_tag_text(block, "id").and_then(|v| first_profile(&v)) {
                return Some(id);
            }
        }
        rest = &after[end + close.len()..];
    }
    None
}

fn default_maven_profile(p: &Project, pom_path: &str) -> Option<String> {
    let pom_path = if pom_path.trim().is_empty() { "pom.xml" } else { pom_path };
    let mut current = relative(pom_path).ok()?;
    let mut starting_pom = true;
    // 启动模块通常继承根聚合 POM 的 profiles；按模块目录逐级向上找到项目根。
    loop {
        match p.read_file(&current) {
            Ok(text) => {
                if let Some(profile) = default_profile_in_pom(&text) {
                    return Some(profile);
                }
            }
            // 配置里的模块 POM 不存在时不能凭根 POM 猜它的默认 profile；中间目录没有聚合 POM 则可以跳过。
            Err(_) if starting_pom => return None,
            Err(_) => {}
        }
        starting_pom = false;
        let Some((parent, _)) = current.rsplit_once('/') else { break; };
        current = match parent.rsplit_once('/') {
            Some((grand, _)) => format!("{grand}/pom.xml"),
            None => "pom.xml".into(),
        };
    }
    None
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct IdeaProfiles {
    enabled: Vec<String>,
    disabled: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProfileSource {
    Jvm,
    Manual,
    MavenPanel,
    PomDefault,
    Unset,
}

impl ProfileSource {
    fn label(&self) -> &'static str {
        match self {
            Self::Jvm => "jvm_args 指定",
            Self::Manual => "手动指定",
            Self::MavenPanel => "跟随 Maven 面板",
            Self::PomDefault => "POM 默认值",
            Self::Unset => "由应用配置决定",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProfileSelection {
    value: String,
    source: ProfileSource,
}

impl ProfileSelection {
    fn unset() -> Self {
        Self { value: String::new(), source: ProfileSource::Unset }
    }
}

fn xml_unescape(value: &str) -> String {
    value.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"")
        .replace("&apos;", "'").replace("&amp;", "&")
}

fn xml_attribute(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    Some(xml_unescape(&tag[start..end]))
}

fn xml_option_value(text: &str, name: &str) -> Option<String> {
    for part in text.split("<option ").skip(1) {
        let tag = part.split('>').next().unwrap_or(part);
        if xml_attribute(tag, "name").as_deref() == Some(name) {
            return xml_attribute(tag, "value");
        }
    }
    None
}

// Maven 工具窗勾选的 Profile 落在项目私有文件 .idea/workspace.xml，而不是 POM。
// 只读取 MavenImportPreferences 的显式启用/禁用列表，不修改工作区状态。
fn parse_workspace_profiles(text: &str) -> Option<IdeaProfiles> {
    let text = without_xml_comments(text);
    let marker = "<component name=\"MavenImportPreferences\">";
    let start = text.find(marker)? + marker.len();
    let rest = &text[start..];
    let end = rest.find("</component>")?;
    let block = &rest[..end];
    let enabled = xml_option_value(block, "explicitlyEnabledProfiles");
    let disabled = xml_option_value(block, "explicitlyDisabledProfiles");
    if enabled.is_none() && disabled.is_none() { return None; }
    let names = |raw: Option<String>| raw.unwrap_or_default().split(',')
        .filter_map(|s| manual_profile(s).ok().filter(|v| !v.is_empty())).collect::<Vec<_>>();
    Some(IdeaProfiles { enabled: names(enabled), disabled: names(disabled) })
}

fn read_idea_profiles(p: &Project) -> Option<IdeaProfiles> {
    let text = p.read_file(".idea/workspace.xml").ok()?;
    parse_workspace_profiles(&text)
}

// 手动值只允许单个安全名称，避免换行、空白或引号破坏 -D 参数。
fn manual_profile(raw: &str) -> Result<String, Error> {
    let value = raw.trim();
    if value.is_empty() { return Ok(String::new()); }
    if value.contains(',') {
        return Err("一次只能指定一个 Spring Profile".into());
    }
    if !value.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')) {
        return Err("Spring Profile 只能包含字母、数字、下划线、短横线和点".into());
    }
    Ok(value.to_owned())
}

fn jvm_profile(c: &Config) -> Option<String> {
    c.jvm_args.iter().rev().find_map(|arg| {
        arg.strip_prefix("-Dspring.profiles.active=")
            .map(|v| v.trim().trim_matches('"').to_owned())
            .filter(|v| !v.is_empty())
    })
}

fn auto_profile(root: &str, pom: &str) -> ProfileSelection {
    let Some(p) = project_for_root(root) else { return ProfileSelection::unset(); };
    if let Some(idea) = read_idea_profiles(&p) {
        if let Some(profile) = idea.enabled.first() {
            return ProfileSelection { value: profile.clone(), source: ProfileSource::MavenPanel };
        }
        // Maven 面板显式停用了默认 profile 时，activeByDefault 不能再生效。
        if let Some(profile) = default_maven_profile(&p, pom) {
            if idea.disabled.iter().any(|off| off == &profile) {
                return ProfileSelection::unset();
            }
            return ProfileSelection { value: profile, source: ProfileSource::PomDefault };
        }
        return ProfileSelection::unset();
    }
    match default_maven_profile(&p, pom) {
        Some(profile) => ProfileSelection { value: profile, source: ProfileSource::PomDefault },
        None => ProfileSelection::unset(),
    }
}

fn effective_profile(root: &str, c: &Config) -> ProfileSelection {
    if let Some(value) = jvm_profile(c) {
        return ProfileSelection { value, source: ProfileSource::Jvm };
    }
    match c.profile_mode.as_deref() {
        Some("auto") => auto_profile(root, &c.pom),
        Some("manual") => match manual_profile(&c.profile) {
            Ok(value) if value.is_empty() => ProfileSelection::unset(),
            Ok(value) => ProfileSelection { value, source: ProfileSource::Manual },
            // 旧版可能把 Maven 占位符原样落盘；直接调用 configs 时也不能让它进入启动参数。
            Err(_) if c.profile.contains('@') || c.profile.contains("${") => auto_profile(root, &c.pom),
            Err(_) => ProfileSelection { value: c.profile.trim().to_owned(), source: ProfileSource::Manual },
        },
        // 兼容未经过 load 的旧 Config：有合法手写值按手动，否则回退 POM 默认。
        _ => match first_profile(&c.profile) {
            Some(value) => ProfileSelection { value, source: ProfileSource::Manual },
            None => auto_profile(root, &c.pom),
        },
    }
}

fn repair_profile(root: &str, c: &mut Config) -> bool {
    let before = (c.profile.clone(), c.profile_mode.clone());
    match c.profile_mode.as_deref() {
        None => {
            // 0.6.6 的无模式配置：等于 POM 默认或占位符/空值的是旧版自动推导结果，迁移为跟随面板；
            // 与默认值不同的合法值是用户手写覆盖，保留为 manual。
            let default = project_for_root(root).and_then(|p| default_maven_profile(&p, &c.pom));
            let old_manual = first_profile(&c.profile).filter(|_| !c.profile.contains('@') && !c.profile.contains("${"));
            if old_manual.is_some() && old_manual != default {
                c.profile_mode = Some("manual".into());
                c.profile = old_manual.unwrap_or_default();
            } else {
                c.profile_mode = Some("auto".into());
                c.profile = auto_profile(root, &c.pom).value;
            }
        }
        Some("auto") => { c.profile = auto_profile(root, &c.pom).value; }
        Some("manual") => match manual_profile(&c.profile) {
            Ok(value) => c.profile = value,
            Err(_) if c.profile.contains('@') || c.profile.contains("${") => {
                c.profile_mode = Some("auto".into());
                c.profile = auto_profile(root, &c.pom).value;
            }
            Err(_) => {}
        },
        _ => {}
    }
    before != (c.profile.clone(), c.profile_mode.clone())
}

fn profile_candidates(root: &str, c: &Config) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(p) = project_for_root(root) {
        if let Some(idea) = read_idea_profiles(&p) {
            names.extend(idea.disabled);
            names.extend(idea.enabled);
        }
        let app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
        names.extend(spring_profiles(&p, app).1);
    }
    if let Some(current) = first_profile(&c.profile) { names.push(current); }
    names.sort();
    names.dedup();
    names
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaunchMode {
    /// 启动模块 runtime 依赖缓存有效，使用稳定 @argfile 以 exploded classes 启动。
    Exploded { main_class: String },
    /// 缺依赖缓存：先后台生成启动模块 runtime 依赖，完成后继续启动一次。
    NeedsDeps { main_class: String },
    /// 无 Exploded（外部 JAR、主类未知或普通调试 JAR）：沿用托管 JAR 打包/启动。
    ManagedJar,
    /// 外部手选 JAR 原样保留。
    ExternalJar,
    /// 普通非 Debug/兼容启动。
    Ordinary,
}

fn is_external_debug_jar(_p: &Project, root: &str, c: &Config) -> bool {
    matches!(c.engine.as_str(), "debug" | "echo") && c.launch == "java" && auto::java_jar_arg(c).is_some()
        && auto::managed_java_jar(_p, root, c).is_none()
}

fn launch_main_class(p: &Project, root: &str, c: &Config) -> Option<String> {
    let module_app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
    resolve_main_class(p, root, c, module_app)
}

/// 统一的实际启动模式判定：运行、准备、重启、修复与编译后交接共用。
pub(crate) fn launch_mode(p: &Project, root: &str, c: &Config) -> Result<LaunchMode, Error> {
    if !matches!(c.engine.as_str(), "debug" | "echo") { return Ok(LaunchMode::Ordinary); }
    if is_external_debug_jar(p, root, c) { return Ok(LaunchMode::ExternalJar); }
    // `debug` 引擎走宿主 Java 调试器，当前 OpenIDEA 会以 `can't be debugged` 拒绝启动；
    // 因此仅 `echo` 引擎使用 Exploded `@classpath.argfile` 启动（免打 Fat Jar）。
    let exploded_allowed = c.engine == "echo" && c.build_tool == "mvn" && (c.launch == "maven-boot" || c.launch == "java");
    if exploded_allowed {
        if let Some(meta) = exploded::cache_status(p, root, c)? {
            if !meta.main_class.is_empty() {
                return Ok(LaunchMode::Exploded { main_class: meta.main_class });
            }
            if let Some(main_class) = launch_main_class(p, root, c) {
                return Ok(LaunchMode::Exploded { main_class });
            }
        } else if let Some(main_class) = launch_main_class(p, root, c) {
            return Ok(LaunchMode::NeedsDeps { main_class });
        }
    }
    if auto::uses_debug_jar(c) || auto::managed_java_jar(p, root, c).is_some() {
        Ok(LaunchMode::ManagedJar)
    } else if c.launch == "java" && auto::java_jar_arg(c).is_some() {
        Ok(LaunchMode::ExternalJar)
    } else {
        Ok(LaunchMode::Ordinary)
    }
}

pub(crate) fn write_exploded_launch(p: &Project, root: &str, c: &Config, agent: &[String], jvm: &[String], main_class: &str) -> Result<Option<String>, Error> {
    let Some(_meta) = exploded::cache_status(p, root, c)? else { return Ok(None); };
    let deps_cp = p.read_file(exploded::DEPS_FILE)?;
    let path = exploded::write_exploded_argfile(p, root, c, agent, jvm, main_class, &c.app_args, &deps_cp)?;
    Ok(Some(path))
}

pub(crate) fn compose_jvm_args(root: &str, c: &Config) -> Vec<String> {
    let mut jvm: Vec<String> = Vec::new();
    let selection = effective_profile(root, c);
    if !selection.value.is_empty() && selection.source != ProfileSource::Jvm {
        jvm.push(format!("-Dspring.profiles.active={}", selection.value));
    }
    if matches!(c.engine.as_str(), "echo" | "debug")
        && is_jbr_java(&java_program(root))
        && !c.jvm_args.iter().any(|arg| arg.contains("AllowEnhancedClassRedefinition"))
    {
        jvm.push("-XX:+AllowEnhancedClassRedefinition".into());
    }
    if matches!(c.engine.as_str(), "echo" | "debug")
        && !c.jvm_args.iter().any(|arg| arg.contains("TieredStopAtLevel") || arg.contains("TieredCompilation"))
    {
        jvm.push("-XX:TieredStopAtLevel=1".into());
    }
    jvm.extend(c.jvm_args.clone());
    jvm
}

fn configs(root: &str, c: &Config, agent: &[String]) -> Result<Vec<PluginRunConfiguration>, Error> {
    validate(c)?;
    if !c.enabled { return Ok(vec![]); }
    // profile 只在用户没手写 -Dspring.profiles.active 时才注入，避免与 jvm_args 重复。
    let mut jvm: Vec<String> = Vec::new();
    // 即使调用方直接传入未经 load 的旧配置，也绝不把 @...@ / ${...} 写进启动参数。
    jvm.extend(compose_jvm_args(root, c));
    let module_app = c.pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/');
    // 统一启动模式：仅把超长 -cp 写入稳定 @classpath.argfile（避开 Windows 32KB 命令行限制），
    // JVM/Agent/主类/程序参数直接留在运行配置 args 中，供宿主 Java 调试器识别为 Application 启动。
    let mut exploded_launch: Option<(String, String)> = None;
    if let Some(p) = project_for_root(root) {
        match launch_mode(&p, root, c)? {
            LaunchMode::Exploded { main_class } => {
                let _ = write_exploded_launch(&p, root, c, agent, &jvm, &main_class)?;
                exploded_launch = Some((join(&exploded::normalize_abs(root), exploded::CLASSPATH_ARGFILE), main_class));
            }
            LaunchMode::NeedsDeps { main_class } => {
                // 配置保持静态且首次启动有效：依赖任务完成后会写出同一 classpath.argfile。
                exploded_launch = Some((join(&exploded::normalize_abs(root), exploded::CLASSPATH_ARGFILE), main_class));
            }
            _ => {}
        }
    }
    // debug 引擎由宿主调试器直接启动 java：`mvn spring-boot:run` 会把 300+ 依赖的
    // classpath 展开进 CreateProcess 命令行，yudao 这类工程必撞 error=206。
    // 已打包出 fat jar 时改走 `java -jar`，类路径留在 jar 内，命令行只剩一百多字符，
    // 宿主的 JDWP 参数也能直接挂到这个 java 进程上。
    let debug_jar = if c.engine == "debug" && c.launch == "maven-boot" {
        debug_expected_or_existing_jar(root, module_app)
    } else { None };
    let (program, args): (String, Vec<String>) = if let Some((cp_argfile, main_class)) = exploded_launch {
        let mut args = agent.to_vec();
        // JVM/Profile 参数已随 classpath 动态写入 argfile，切换 Profile 后重启服务即生效。
        args.push(format!("@{}", cp_argfile));
        args.push(main_class);
        args.extend(c.app_args.clone());
        (host_program(root), args)
    } else if c.launch == "maven-boot" {
        if c.engine == "debug" {
            if let Some(jar) = debug_jar {
                let mut args = agent.to_vec();
                args.extend(jvm.iter().cloned());
                args.push("-jar".into());
                args.push(jar);
                args.extend(c.app_args.clone());
                (host_program(root), args)
            } else {
                let mut inner = agent.to_vec();
                inner.extend(jvm.iter().cloned());
                let mut args = vec!["-f".into(), relative(&c.pom)?, "spring-boot:run".into(), format!("-Dspring-boot.run.jvmArguments={}", jvm_words(&inner)?)];
                if !c.app_args.is_empty() { args.push(format!("-Dspring-boot.run.arguments={}", jvm_words(&c.app_args)?)); }
                ("mvn".to_owned(), args)
            }
        } else {
        let mut inner = agent.to_vec();
        inner.extend(jvm.iter().cloned());
        let mut args = vec!["-f".into(), relative(&c.pom)?, "spring-boot:run".into(), format!("-Dspring-boot.run.jvmArguments={}", jvm_words(&inner)?)];
        // application arguments are configured separately from JVM arguments.
        if !c.app_args.is_empty() { args.push(format!("-Dspring-boot.run.arguments={}", jvm_words(&c.app_args)?)); }
        // hotswap 引擎必须让 Maven 和它 fork 的 Spring Boot JVM 都跑在 JBR 上。
        // 宿主拒绝动态配置里的 JAVA_HOME（继承环境已有同名变量），所以不用 mvn.cmd，
        // 而是用已授权的 JBR java 直接运行 Maven 的 classworlds 启动器。
        if c.engine == "hotswap" {
            let args = hotswap::maven_launcher(root, args)?;
            (hotswap::PROGRAM.to_owned(), args)
        } else { ("mvn".to_owned(), args) }
        }
    } else {
        let mut args = agent.to_vec();
        args.extend(jvm.iter().cloned());
        let mut java_args = c.java_args.clone();
        // 项目内托管 JAR 统一使用规范化相对路径，确保启动路径与打包后 exists 校验的路径完全一致。
        if let Some(rel) = project_for_root(root).and_then(|p| auto::managed_java_jar(&p, root, c)) {
            if let Some(pos) = java_args.iter().position(|a| a == "-jar") {
                if pos + 1 < java_args.len() {
                    java_args[pos + 1] = rel;
                }
            }
        }
        args.extend(java_args);
        args.extend(c.app_args.clone());
        let program = if c.engine == "hotswap" { hotswap::PROGRAM.to_owned() } else { host_program(root) };
        (program, args)
    };
    let entry = |id: &str, name: &str, program: &str, args: Vec<String>| PluginRunConfiguration {
        id: id.into(), name: name.into(), program: program.into(), args, cwd: Some(root.into()), ..Default::default()
    };
    // 先算出 app 的 JVM 参数占比再消费 args，超长时把责任段直接报给用户。
    let jvm_hint = args.iter().filter(|a| a.starts_with("-Dspring-boot.run.")).map(|a| a.len()).sum::<usize>();
    // hotswap 的 maven-boot 实际是 JBR java.exe 直接启动 Maven 启动器，不经过 cmd.exe。
    let argv_limit = if c.launch == "maven-boot" && c.engine != "hotswap" { SHELL_ARGV_LIMIT } else { DIRECT_ARGV_LIMIT };
    check_argv(&program, &args, jvm_hint, argv_limit)?;
    let mut compile_args = c.compile_args.clone();
    if c.build_tool == "mvn" && !compile_args.iter().any(|a| a == "-nsu" || a == "--no-snapshot-updates") {
        compile_args.insert(0, "-nsu".into());
    }
    let mut entries = vec![
        entry("app", match c.engine.as_str() { "echo" => "Echo Hot Reload: Run Application", "hotswap" => "Echo Hot Reload: Hotswap", "debug" => "Echo Hot Reload: Debug（宿主重定义 + Spring 刷新）", _ => "Echo Hot Reload: JRebel（可选引擎）" }, &program, args),
        entry("compile", "Echo Hot Reload: Compile Updates", &c.build_tool, compile_args),
    ];
    if c.build_tool == "mvn" {
        entries.push(entry("repair", "Echo Hot Reload: 修复编译产物", &c.build_tool, repair_maven_args(&c.compile_args)));
        entries.push(entry("repair-clean", "Echo Hot Reload: 受限模块清理（同名迁包残留修复）", &c.build_tool, repair_clean_maven_args(&c.compile_args)));
        let javac_program = if project_for_root(root).is_some() { host_program(root) } else { "java".to_owned() };
        entries.push(entry("javac", "Echo Hot Reload: 快速编译（后台）", &javac_program, Vec::new()));
        if c.engine == "debug" || c.engine == "echo" {
            entries.push(entry("deps", "Echo Hot Reload: 生成启动模块运行时依赖（后台）", &c.build_tool, Vec::new()));
        }
    }
    if c.engine == "debug" {
        // debug 走 `java -jar`；首次使用或改过依赖后需要重新产出 fat jar。
        entries.push(entry("package", "Echo Hot Reload: 打包 Fat Jar（首次/改依赖后运行一次）", &c.build_tool, package_maven_args(&c.compile_args)));
    }
    check_argv(&entries[1].program, &entries[1].args, 0, SHELL_ARGV_LIMIT)?;
    Ok(entries)
}

fn is_main_class_name(value: &str) -> bool {
    if value.is_empty() { return false; }
    value.split('.').all(|part| {
        let mut chars = part.chars();
        match chars.next() {
            Some(c) if c == '_' || c == '$' || c.is_alphabetic() => chars.all(|ch| ch == '_' || ch == '$' || ch.is_alphanumeric()),
            _ => false,
        }
    })
}

fn java_args_main_class(java_args: &[String]) -> Option<String> {
    let value_options = ["-cp", "-classpath", "--class-path", "-p", "--module-path", "--add-modules", "--add-opens", "--add-exports", "--patch-module", "--upgrade-module-path", "--enable-native-access"];
    let mut i = 0usize;
    while i < java_args.len() {
        let arg = java_args[i].trim();
        if arg == "-jar" { return None; }
        if value_options.contains(&arg) {
            i += 2;
            continue;
        }
        if arg.starts_with('-') || arg.starts_with('@') {
            i += 1;
            continue;
        }
        if is_main_class_name(arg) { return Some(arg.to_owned()); }
        i += 1;
    }
    None
}

fn resolve_main_class(p: &Project, root: &str, c: &Config, module_app: &str) -> Option<String> {
    if let Some(main_class) = java_args_main_class(&c.java_args) {
        return Some(main_class);
    }
    let mut poms: Vec<String> = Vec::new();
    let configured_pom = c.pom.trim().replace('\\', "/");
    if !configured_pom.is_empty() { poms.push(configured_pom); }
    if !poms.iter().any(|pom| pom == "pom.xml") { poms.push("pom.xml".into()); }
    for pom in poms {
        let Ok(raw) = p.read_file(&pom) else { continue; };
        let text = without_xml_comments(&raw);
        for tag in ["mainClass", "start-class"] {
            if let Some(value) = xml_tag_text(&text, tag) {
                if is_main_class_name(&value) { return Some(value); }
            }
        }
    }
    let root = root.replace('\\', "/");
    let source_root = if module_app.is_empty() { "src/main/java".to_owned() } else { format!("{module_app}/src/main/java") };
    let root_prefix = format!("{}/", root.trim_end_matches('/'));
    let mut files = Vec::new();
    for pattern in [format!("{source_root}/**/*Application.java"), format!("{source_root}/**/*App.java")] {
        if let Ok(found) = p.find_files(&pattern, 200) { files.extend(found); }
    }
    files.sort();
    files.dedup();
    for path in files {
        let abs = path.replace('\\', "/");
        let Some(rel) = abs.strip_prefix(&root_prefix) else { continue; };
        let name = rel.rsplit('/').next().unwrap_or("");
        let Ok(text) = p.read_file(&abs) else { continue; };
        if !(text.contains("@SpringBootApplication") || text.contains("@SpringBootConfiguration")) { continue; }
        let stem = name.trim_end_matches(".java");
        let pkg = match fast::declared_package(&text) {
            fast::PackageDecl::Known(pkg) => pkg,
            fast::PackageDecl::Uncertain => continue,
        };
        let main_class = if pkg.is_empty() { stem.to_owned() } else { format!("{pkg}.{stem}") };
        if is_main_class_name(&main_class) { return Some(main_class); }
    }
    None
}

/// 修复编译沿用项目 Maven、profile 与其他参数，但移除并行与原有模块选择，
/// 由调用方按异常模块追加 `-pl ... -am`。compiler 3.11.0 的强制重编依赖
/// 只失效异常模块的 maven-status 增量列表（默认 incremental=true 检测到变化后重编全部源）。
/// 同时剥离 clean，避免基础配置被宿主直接运行或复用时触发全局清理。
fn repair_maven_args(compile_args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < compile_args.len() {
        let arg = &compile_args[i];
        if arg == "-T" || arg == "--threads" {
            i += 2;
            continue;
        }
        if (arg.starts_with("-T") && arg.len() > 2) || arg.starts_with("--threads=") {
            i += 1;
            continue;
        }
        if arg == "-pl" || arg == "--projects" {
            i += 2;
            continue;
        }
        if arg.starts_with("--projects=") || (arg.starts_with("-pl") && arg.len() > 3) {
            i += 1;
            continue;
        }
        if arg == "-am" || arg == "--also-make" {
            i += 1;
            continue;
        }
        // clean 只能由确认后的模块级动态参数携带，基础配置绝不保留。
        if arg == "clean" {
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

/// 受限模块清理的基础配置：只保留 profile/跳过测试等无副作用参数，
/// 剥离 clean 与其他生命周期目标（clean/compile/package 等）。
/// 宿主直接运行本配置不会触发任何清理；确认后仅动态追加 `-pl <迁包模块> clean`。
fn repair_clean_maven_args(compile_args: &[String]) -> Vec<String> {
    let mut out = repair_maven_args(compile_args);
    out.retain(|arg| !is_maven_lifecycle_goal(arg));
    out
}

fn is_maven_lifecycle_goal(arg: &str) -> bool {
    matches!(
        arg,
        "validate"
            | "compile"
            | "test"
            | "package"
            | "verify"
            | "install"
            | "deploy"
            | "clean"
            | "site"
            | "resources"
            | "process-resources"
            | "process-classes"
            | "process-test-resources"
            | "process-test-classes"
    ) || arg.starts_with("spring-boot:")
}

fn maven_property<'a>(arg: &'a str, name: &str) -> Option<Option<&'a str>> {
    let rest = arg.strip_prefix("-D")?;
    match rest.split_once('=') {
        Some((key, value)) if key == name => Some(Some(value)),
        None if rest == name => Some(None),
        _ => None,
    }
}

fn strip_parallel_maven_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-T" || arg == "--threads" {
            i += 2;
            continue;
        }
        if (arg.starts_with("-T") && arg.len() > 2) || arg.starts_with("--threads=") {
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

/// 默认跳过测试（-DskipTests / -DskipTests=true）且未显式设置 maven.test.skip、
/// 也没有明确测试意图（-DskipTests=false、-Dmaven.test.skip=false、-Dtest=...）时，
/// 打包补 -Dmaven.test.skip=true，跳过测试源码编译，避免测试代码错误阻塞本地启动准备。
fn needs_maven_test_skip(args: &[String]) -> bool {
    let mut skip_tests = false;
    let mut explicit_skip_property = false;
    let mut test_intent = false;
    for arg in args {
        if let Some(value) = maven_property(arg, "skipTests") {
            match value {
                None => skip_tests = true,
                Some(v) if v.eq_ignore_ascii_case("true") => skip_tests = true,
                Some(v) if v.eq_ignore_ascii_case("false") => test_intent = true,
                _ => {}
            }
        }
        if let Some(value) = maven_property(arg, "maven.test.skip") {
            explicit_skip_property = true;
            if value.is_some_and(|v| v.eq_ignore_ascii_case("false")) { test_intent = true; }
        }
        if maven_property(arg, "test").is_some() {
            test_intent = true;
        }
    }
    skip_tests && !explicit_skip_property && !test_intent
}

/// 打包沿用模块选择、Maven profile 与其他编译参数，移除 -T/--threads 实现串行，
/// 把 compile 目标替换为 package（没有 compile 时追加，不能覆盖末尾参数）；
/// 本地启动准备默认补 -Dmaven.test.skip=true 时保留原参数与明确测试意图。
fn package_maven_args(compile_args: &[String]) -> Vec<String> {
    let add_skip = needs_maven_test_skip(compile_args);
    let mut out = strip_parallel_maven_args(compile_args);
    if let Some(pos) = out.iter().rposition(|arg| arg == "compile") {
        out[pos] = "package".into();
    } else {
        out.push("package".into());
    }
    if add_skip {
        let pos = out.iter().rposition(|arg| arg == "package").unwrap_or(out.len());
        out.insert(pos, "-Dmaven.test.skip=true".into());
    }
    out
}

/// 优先使用宿主已同步的 Maven 模块列表（需要 build.read）；未授权或未同步时由现有 POM 扫描补足。
fn maven_module_dirs(p: &Project, root: &str) -> Vec<String> {
    let mut dirs = Vec::new();
    let root = root.replace('\\', "/");
    let prefix = format!("{}/", root.trim_end_matches('/'));
    if let Ok(projects) = p.maven_projects() {
        for m in projects {
            let raw = m.dir.trim().replace('\\', "/");
            let rel = raw.strip_prefix(&prefix).unwrap_or(&raw);
            if let Ok(rel) = relative(rel) {
                if !rel.is_empty() && !dirs.contains(&rel) { dirs.push(rel); }
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

fn setup_manual(p: &Project) -> Result<Config, Error> {
    let root = p.root()?.replace('\\', "/");
    let mut candidates = vec![String::new()];
    for dir in maven_module_dirs(p, &root) { candidates.push(dir); }
    for glob in ["**/pom.xml", "**/build.gradle", "**/build.gradle.kts"] {
        for path in p.find_files(glob, 1000)? {
            let path = path.replace('\\', "/");
            if let Some(rel) = path.strip_prefix(&format!("{}/", root.trim_end_matches('/'))) {
                if let Some((dir, _)) = rel.rsplit_once('/') { candidates.push(relative(dir)?); }
            }
        }
    }
    candidates.sort(); candidates.dedup();
    let items: Vec<_> = candidates.iter().map(|m| PickItem::new(if m.is_empty() { "." } else { m }, if m.is_empty() { ". (项目根目录)" } else { m })).collect();
    let selected = host::pick_many("选择热更新模块（至少一个）", &items)?.ok_or(Error::Cancelled)?;
    if selected.is_empty() { return Err("至少选择一个模块".into()); }
    let maven = p.exists("pom.xml")?;
    let mode = host::pick("选择启动方式", &[
        PickItem::new("maven-boot", "Maven Spring Boot（Boot 2.x/3.x）"),
        PickItem::new("java", "直接 Java（需填写主类/类路径或 -jar）"),
    ])?.ok_or(Error::Cancelled)?;
    let mut c = Config {
        engine: new_engine_for(&root)?,
        enabled: true, launch: mode, pom: "pom.xml".into(), profile: String::new(), profile_mode: auto_profile_mode(), java_args: vec!["-cp".into(), "target/classes".into(), "com.example.Application".into()],
        jvm_args: vec![], app_args: vec![], build_tool: if maven { "mvn" } else { "gradle" }.into(),
        // 默认串行编译，不使用 -T/--threads 等并行标志；Gradle 分支保持 classes。
        compile_args: if maven { vec!["-DskipTests".into(), "compile".into()] } else { vec!["classes".into()] },
        modules: selected.iter().map(|m| Module {
            path: if m == "." { String::new() } else { m.clone() },
            enabled: true,
            classes: if maven { vec!["target/classes".into()] } else { vec!["build/classes/java/main".into(), "build/resources/main".into()] },
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        }).collect(),
    };
    let edited = host::input_multiline("检查项目配置：多模块请设置应用 pom；直接 Java 请替换 java_args 示例。每个数组元素是一个参数。", Some(&serde_json::to_string_pretty(&c).map_err(|e| e.to_string())?))?.ok_or(Error::Cancelled)?;
    c = serde_json::from_str(&edited).map_err(|e| format!("配置 JSON 无效: {e}"))?;
    validate(&c)?;
    Ok(c)
}

fn setup(p: &Project) -> Result<Config, Error> {
    let root = p.root()?.replace('\\', "/");
    let maven_dirs = maven_module_dirs(p, &root);
    if !p.exists("pom.xml")? && maven_dirs.is_empty() { return setup_manual(p); }
    let mut poms = vec![String::new()];
    poms.extend(maven_dirs);
    for path in p.find_files("**/pom.xml", 1000)? {
        let path = path.replace('\\', "/");
        if let Some(rel) = path.strip_prefix(&format!("{}/", root.trim_end_matches('/'))) {
            if let Some((dir, _)) = rel.rsplit_once('/') { poms.push(relative(dir)?); }
        }
    }
    poms.sort(); poms.dedup();
    let mut launch = Vec::new();
    let mut source_modules = std::collections::BTreeSet::new();
    // 先按文件名筛出启动类候选再读文件：原实现对每个 .java 都做一次跨 WASM 边界 read_file，
    // 大项目下最多 5000 次 IPC，初始化会明显卡顿。
    for path in p.find_files("**/*.java", 5000)? {
        let path = path.replace('\\', "/");
        let Some(rel) = path.strip_prefix(&format!("{}/", root.trim_end_matches('/'))) else { continue; };
        if !rel.contains("/src/main/java/") { continue; }
        let Some(module) = poms.iter().filter(|m| {
            let prefix = if m.is_empty() { "src/main/java/".to_owned() } else { format!("{m}/src/main/java/") };
            rel.starts_with(&prefix)
        }).max_by_key(|m| m.len()) else { continue; };
        source_modules.insert(module.clone());
        let name = rel.rsplit('/').next().unwrap_or("");
        if !(name.ends_with("Application.java") || name.ends_with("App.java")) { continue; }
        if let Ok(text) = p.read_file(&path) {
            if text.contains("@SpringBootApplication") || text.contains("@SpringBootConfiguration") { launch.push(module.clone()); }
        }
    }
    launch.sort(); launch.dedup();
    if launch.is_empty() || source_modules.is_empty() { return setup_manual(p); }
    let app = if launch.len() == 1 {
        launch[0].clone()
    } else {
        let choices: Vec<_> = launch.iter().map(|module| PickItem::new(module, module)).collect();
        host::pick("发现多个 Spring Boot 启动模块，请选择要运行的服务", &choices)?.ok_or(Error::Cancelled)?
    };
    let modules = source_modules.into_iter().map(|path| Module {
        rebel_file: "src/main/resources/rebel.xml".into(),
        path: path.clone(), enabled: true, classes: vec!["target/classes".into()], resources: vec!["src/main/resources".into()],
    }).collect::<Vec<_>>();
    // 已有可运行的 fat jar 时直接走 `java -jar`：classpath 在 jar 内，
    // 不会像 spring-boot:run 那样把 385 个依赖拼成 4 万字符撞上 CreateProcess 的 32767 上限。
    // debug 引擎首次无 jar 时也按 POM 推导预期目标，保证首次启动路径与打包后目标一致。
    let engine = new_engine_for(&root)?;
    let (launch, java_args) = match find_fat_jar(&p, &app, &root) {
        Some(jar) => ("java".to_owned(), vec!["-jar".to_owned(), jar]),
        None if engine == "debug" => match expected_fat_jar(&p, &app) {
            Some(jar) => ("java".to_owned(), vec!["-jar".to_owned(), jar]),
            None => ("maven-boot".to_owned(), Vec::new()),
        },
        None => ("maven-boot".to_owned(), Vec::new()),
    };
    Ok(Config {
        engine,
        enabled: true, launch, profile: String::new(), profile_mode: auto_profile_mode(),
        pom: if app.is_empty() { "pom.xml".into() } else { format!("{app}/pom.xml") },
        java_args, jvm_args: vec![], app_args: vec![], build_tool: "mvn".into(),
        // 串行 reactor；-pl + -am 保证改动模块的上游也一起重编，否则热更新引擎监视的
        // target/classes 不会更新，热替换不触发。
        compile_args: if app.is_empty() { vec!["-DskipTests".into(), "compile".into()] } else { vec!["-pl".into(), app, "-am".into(), "-DskipTests".into(), "compile".into()] },
        modules,
    })
}

#[derive(Default)]
struct Integration;

fn status_file_changed(event: &openidea_plugin::Event) -> bool {
    let is_status = |path: &str| {
        let path = path.replace('\\', "/").to_ascii_lowercase();
        path == ".echo-agent/status.json" || path.ends_with("/.echo-agent/status.json")
    };
    match event {
        openidea_plugin::Event::FilesChanged(changed) => changed.created.iter()
            .chain(&changed.modified)
            .chain(&changed.removed)
            .any(|path| is_status(path)),
        openidea_plugin::Event::FileSaved(path) => is_status(path),
        _ => false,
    }
}

const EVENT_SLOW_MS: u128 = 200;

fn event_type_name(event: &openidea_plugin::Event) -> String {
    match event {
        openidea_plugin::Event::DocumentChanged(_) => "document-changed".into(),
        openidea_plugin::Event::WebSocketReady(_) => "websocket-ready".into(),
        openidea_plugin::Event::FileOpened(_) => "file-opened".into(),
        openidea_plugin::Event::FileSaved(_) => "file-saved".into(),
        openidea_plugin::Event::FilesChanged(_) => "files-changed".into(),
        openidea_plugin::Event::EditorFocused(_) => "editor-focused".into(),
        openidea_plugin::Event::ActionPerformed(_) => "action-performed".into(),
        openidea_plugin::Event::VcsChanged(_) => "vcs-changed".into(),
        openidea_plugin::Event::Scheduled => "scheduled".into(),
        openidea_plugin::Event::Timer(_) => "timer".into(),
        openidea_plugin::Event::ProjectClosed(_) => "project-closed".into(),
        openidea_plugin::Event::WatchedFilesChanged(_) => "watched-files-changed".into(),
        openidea_plugin::Event::Other { kind, .. } => kind.clone(),
        _ => "unknown".into(),
    }
}

fn event_types_summary(events: &[openidea_plugin::Event]) -> String {
    let mut names: Vec<String> = Vec::new();
    for event in events {
        let name = event_type_name(event);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join(",")
}

fn log_slow_event_handling(events: &[openidea_plugin::Event], elapsed_ms: u128) {
    if elapsed_ms >= EVENT_SLOW_MS {
        host::log(
            openidea_plugin::LogLevel::Warn,
            &format!("Echo Hot Reload: 事件处理慢耗时 {elapsed_ms}ms（事件类型：{}）", event_types_summary(events)),
        );
    }
}

impl Plugin for Integration {
    fn activate(&mut self, _: &openidea_plugin::Context) -> Result<(), Error> {
        auto::clear_reactor_caches();
        auto::subscribe()?;
        redefined::subscribe()?;
        auto::restore_global_status();
        let old_jars = echo::old_agent_jars_count();
        if old_jars > 2 {
            host::log(openidea_plugin::LogLevel::Info, &format!("Echo Hot Reload: 插件数据目录存在 {old_jars} 个历史 echo-agent-*.jar（SDK 不支持自动删除，可按需手动清理旧版）。"));
        }
        Ok(())
    }

    fn deactivate(&mut self) {
        compiler::release_all();
    }

    fn handle_events(&mut self, events: &[openidea_plugin::Event], ctx: &Invocation) {
        let started = std::time::Instant::now();
        let refresh_modules = ctx.project().is_some() && events.iter().any(|event| {
            event.run_started().is_some()
                || event.run_exited().is_some()
                || matches!(event, openidea_plugin::Event::Other { kind, .. } if kind == "java-classes-redefined")
                || status_file_changed(event)
        });
        auto::events(events, ctx);
        redefined::events(events, ctx);
        if refresh_modules {
            host::refresh_view("modules");
        }
        log_slow_event_handling(events, started.elapsed().as_millis());
    }

    fn run_command(&mut self, id: &str, ctx: &Invocation, _: Option<&str>) -> Result<Option<String>, Error> {
        let p = ctx.project().ok_or("请先打开项目；Agent 路径在 Settings > Plugins > Echo Hot Reload 设置")?;
        let root = p.root()?;
        let id = match id {
            "run-idle" | "run-preparing" | "run-running" => "run",
            "compile-idle" | "compile-compiling" | "compile-ok" | "compile-failed" => "compile",
            "auto-toggle-on" | "auto-toggle-off" | "auto-toggle-unknown" => "auto-toggle",
            other => other,
        };
        match id {
            "auto-toggle" => {
                let c = load(&root)?.ok_or("请先初始化热更新配置")?;
                auto::toggle(&p, &c)
            }
            "setup" | "configure" => {
                let previous = if id == "configure" {
                    Some(load(&root)?.ok_or("请先选择热部署模块以初始化项目")?)
                } else {
                    None
                };
                let mut c = if let Some(previous) = &previous {
                    let text = host::input_multiline("编辑 Echo Hot Reload 项目配置", Some(&serde_json::to_string_pretty(previous).map_err(|e| e.to_string())?))?.ok_or(Error::Cancelled)?;
                    serde_json::from_str(&text).map_err(|e| format!("配置 JSON 无效: {e}"))?
                } else { setup(&p)? };
                // 在 JSON 中手改 profile 而没改 profile_mode 时，把非空的有效值视为手动指定；
                // 仅修改其他字段或粘回旧占位符时仍保持自动模式。
                if c.profile_mode.as_deref() == Some("auto") {
                    let keep_auto = previous.as_ref().is_some_and(|old| old.profile_mode == c.profile_mode && old.profile == c.profile);
                    if !keep_auto && !c.profile.trim().is_empty() && manual_profile(&c.profile).is_ok() {
                        c.profile_mode = Some("manual".into());
                    }
                }
                // 手动编辑仍可能粘回 Maven 占位符，保存前按项目 POM 再解析一次。
                repair_profile(&root, &mut c);
                validate(&c)?;
                // Preflight launch arguments before writing mappings or enabling the project.
                let agent = global_agent(&root, &c)?;
                configs(&root, &c, &agent)?;
                generate(&p, &c)?;
                save(&root, &c)?;
                compiler::release(&root);
                auto::refresh_status(&root)?;
                let _ = auto::record_issues(&p, &root, &c);
                Ok(Some("配置已保存并生成映射。若启动方式或参数有变化，请完全重载 Echo Hot Reload 插件（或重启 OpenIDEA）刷新运行配置；仅模块映射变化则重启服务即可。".into()))
            }
            "disable" => {
                auto::pause(&root)?;
                compiler::release_now(&root);
                if let Some(mut c) = load(&root)? { c.enabled = false; save(&root, &c)?; }
                Ok(Some("已禁用此项目的热更新启动入口。正在运行的服务需手动停止；rebel.xml 和备份文件保留。".into()))
            }
            "reset" => {
                if !host::confirm("重置项目配置", "将清除当前项目保存的 Echo Hot Reload 配置和自动编译状态；不会删除项目文件、rebel.xml 或备份。确定继续吗？")? {
                    return Err(Error::Cancelled);
                }
                auto::reset(&root)?;
                compiler::release_now(&root);
                scoped_delete(CONFIG, &root)?;
                clear_ui_message(&root);
                Ok(Some("项目配置已重置。再次运行「运行服务」即可重新初始化。".into()))
            }
            "compile-check" | "compile-repair" => {
                let c = load(&root)?.ok_or("请先初始化项目")?;
                if !c.enabled { return Err("此项目尚未启用热更新".into()); }
                if id == "compile-check" { auto::check(&p, &root, &c).map(Some) }
                else { auto::repair(&p, &root, &c).map(Some) }
            }
            "run" | "restart-service" | "compile" => {
                let Some(c) = load(&root)? else {
                    if id == "run" {
                        let c = setup(&p)?;
                        validate(&c)?;
                        let agent = global_agent(&root, &c)?;
                        configs(&root, &c, &agent)?;
                        generate(&p, &c)?;
                        save(&root, &c)?;
                        auto::refresh_status(&root)?;
                        let _ = auto::record_issues(&p, &root, &c);
                        return Ok(Some("项目配置已保存。请完全重载 Echo Hot Reload 插件（或重启 OpenIDEA）刷新运行配置，再在右上角选择对应引擎的 Run Application 启动。".into()));
                    }
                    return Err("请先选择热部署模块以初始化项目".into());
                };
                if !c.enabled { return Err("此项目尚未启用热更新".into()); }
                if id == "compile" { return auto::manual(&p, &c); }
                let agent = global_agent(&root, &c)?;
                configs(&root, &c, &agent)?;
                generate(&p, &c)?;
                if id == "run" {
                    return auto::run_service(&p, &root, &c);
                }
                if id == "restart-service" {
                    return auto::restart_service(&p, &root, &c);
                }
                host::start_run("compile", &[], false)?;
                Ok(None)
            }
            "reload-status" => {
                let c = load(&root)?.ok_or("请先初始化项目")?;
                match c.engine.as_str() {
                    "echo" => Ok(Some(echo::status(&p)?)),
                    "debug" => Ok(Some(redefined::status(&p, &root)?)),
                    "hotswap" => Ok(Some(hotswap::status(&p)?)),
                    _ => Err("当前使用可选的 JRebel 引擎，请在其应用日志中查看重载结果".into()),
                }
            }
            "refresh-spring" => {
                let c = load(&root)?.ok_or("请先初始化项目")?;
                if c.engine != "debug" {
                    return Err("仅 Debug 宿主热更新引擎使用 Spring 刷新请求".into());
                }
                if !c.enabled { return Err("此项目尚未启用热更新".into()); }
                redefined::refresh_current_agent(&p, &root).map(Some)
            }
            "use-builtin-agent" => {
                let c = load(&root)?.ok_or("请先初始化项目")?;
                if !matches!(c.engine.as_str(), "echo" | "debug") {
                    return Err("仅 Echo / Debug 引擎使用内置 Echo Agent".into());
                }
                let message = echo::use_builtin(&root)?;
                host::refresh_view("modules");
                Ok(Some(message))
            }
            "restore-agent" => {
                let message = echo::restore_manual(&root)?;
                host::refresh_view("modules");
                Ok(Some(message))
            }
            "profile-select" => {
                let mut c = load(&root)?.ok_or("请先初始化项目")?;
                let current = effective_profile(&root, &c);
                let automatic = auto_profile(&root, &c.pom);
                let auto_label = if automatic.value.is_empty() {
                    "自动跟随 Maven 面板（当前由应用配置决定）".to_owned()
                } else {
                    format!("自动跟随 Maven 面板（当前：{} · {}）", automatic.value, automatic.source.label())
                };
                let mut items = vec![PickItem::new("auto", &auto_label)];
                for name in profile_candidates(&root, &c) {
                    let key = format!("manual:{name}");
                    let label = format!("手动指定：{name}");
                    items.push(PickItem::new(&key, &label));
                }
                items.push(PickItem::new("custom", "手动输入其他 Profile…"));
                let title = "选择 Spring 运行 Profile（Maven 构建 Profile 与 Spring 运行 Profile 是两种开关）";
                let chosen = host::pick(title, &items)?.ok_or(Error::Cancelled)?;
                let (mode, value) = if chosen == "auto" {
                    ("auto", automatic.value)
                } else if let Some(name) = chosen.strip_prefix("manual:") {
                    ("manual", manual_profile(name)?)
                } else if chosen == "custom" {
                    let raw = host::input("Spring Profile（留空表示不注入；输入 auto 恢复自动跟随）", Some(&current.value))?.ok_or(Error::Cancelled)?;
                    if raw.trim().eq_ignore_ascii_case("auto") {
                        ("auto", automatic.value)
                    } else {
                        ("manual", manual_profile(&raw)?)
                    }
                } else {
                    return Err("无效的 Profile 选项".into());
                };
                let changed = c.profile_mode.as_deref() != Some(mode) || c.profile != value;
                c.profile_mode = Some(mode.to_owned());
                c.profile = value;
                validate(&c)?;
                save(&root, &c)?;
                let mut refreshed_argfile = false;
                if let Ok(LaunchMode::Exploded { main_class }) = launch_mode(&p, &root, &c) {
                    if let Ok(agent) = global_agent(&root, &c) {
                        let jvm = compose_jvm_args(&root, &c);
                        refreshed_argfile = write_exploded_launch(&p, &root, &c, &agent, &jvm, &main_class).is_ok();
                    }
                }
                auto::refresh_status(&root)?;
                host::refresh_view("modules");
                let now = effective_profile(&root, &c);
                let shown = if now.value.is_empty() { "未指定（由应用配置决定）".to_owned() } else { now.value };
                let prefix = if changed { "已切换" } else { "当前已是" };
                let tail = if refreshed_argfile {
                    "已同步动态启动参数，直接重启服务即可生效（无需重载插件）。"
                } else {
                    "运行中的服务需重启；若启动命令仍未更新，请完全重载 Echo Hot Reload 插件或重启 OpenIDEA。"
                };
                Ok(Some(format!("{prefix} Spring Profile：{shown}（{}）。{tail}", now.source.label())))
            }
            "engine-select" => {
                let mut c = load(&root)?.ok_or("请先初始化项目")?;
                let activity = auto::view_activity(&root)?;
                if activity.running || activity.run_requested || activity.packaging {
                    return Err("运行服务运行中或正在启动，请先手动停止服务后再切换热更新引擎。".into());
                }
                let chosen = host::pick("切换热更新引擎（切换后需重载插件并重启服务）", &[
                    PickItem::new("echo", "内置 Echo 热更新（普通 Java 启动、无断点，方法体 mode=reload）"),
                    PickItem::new("debug", "Debug 宿主热更新（OpenIDEA 调试重定义 + Echo 刷新 Spring）"),
                ])?.ok_or(Error::Cancelled)?;
                if chosen == c.engine {
                    return Ok(Some(format!(
                        "当前已是 {}。若启动命令未更新，请完全重载 Echo Hot Reload 插件（或重启 OpenIDEA）刷新运行配置。",
                        engine_label(&chosen)
                    )));
                }
                // 选中的引擎必须真实可用；不可用直接报错，绝不静默降级到其他引擎。
                if chosen == "echo" {
                    echo::use_builtin(&root)?;
                }
                engine_ready(&root, &chosen)?;
                let previous_engine = c.engine.clone();
                c.engine = chosen.clone();
                validate(&c)?;
                global_agent(&root, &c)?;
                if let Err(e) = generate(&p, &c) {
                    c.engine = previous_engine;
                    return Err(e);
                }
                save(&root, &c)?;
                host::refresh_view("modules");
                let switched = if chosen == "echo" {
                    "已切换到内置 Echo 热更新（普通 Java 启动、无断点，mode=reload）并保存配置。"
                } else {
                    "已切换到 Debug 宿主热更新（OpenIDEA 调试重定义 + Echo 刷新 Spring）并保存配置。"
                };
                Ok(Some(format!("{switched}请先完全重载 Echo Hot Reload 插件（或重启 OpenIDEA）刷新运行配置，再重启服务使新引擎生效。")))
            }
            "switch-echo" => {
                let mut c = load(&root)?.ok_or("请先初始化项目")?;
                let activity = auto::view_activity(&root)?;
                if activity.running || activity.run_requested || activity.packaging {
                    return Err("运行服务运行中或正在启动，请先手动停止服务后再切换热更新引擎。".into());
                }
                if c.engine == "echo" {
                    return Ok(Some("当前已是内置 Echo 引擎。".to_owned()));
                }
                echo::use_builtin(&root)?;
                engine_ready(&root, "echo")?;
                let previous_engine = c.engine.clone();
                c.engine = "echo".to_owned();
                validate(&c)?;
                global_agent(&root, &c)?;
                if let Err(e) = generate(&p, &c) {
                    c.engine = previous_engine;
                    return Err(e);
                }
                save(&root, &c)?;
                host::refresh_view("modules");
                Ok(Some("已切换到内置 Echo（Exploded 秒启）。请完全重载插件或重启 OpenIDEA 刷新运行配置后再启动服务。".to_owned()))
            }
            "check" => {
                let c = load(&root)?.ok_or("请先初始化项目并设置 Agent 路径")?;
                global_agent(&root, &c)?;
                generate(&p, &c)?;
                host::start_run("agent-check", &[], false)
                    .map_err(|e| check_start_error(&root, &c, e))?;
                Ok(None)
            }
            "open-settings" => {
                host::open_settings(None)?;
                Ok(None)
            }
            _ => Err(Error::NotFound(id.into())),
        }
    }
}

fn run_configuration_list(root: &str) -> Vec<PluginRunConfiguration> {
    let result = (|| {
        let mut list = Vec::new();
        if let Some(c) = load(root)? {
            let agent = global_agent(root, &c)?;
            list.extend(configs(root, &c, &agent)?);
            // 探测型配置必须排在最后：宿主 Run 面板默认选中列表第一项，
            // agent-check 跑的是 `java -agentpath:... -version`，一秒打印版本就 exit 0，
            // 排在前面会让用户点「运行」时看到的就是这条，误以为启动无反应。
            let check_program = check_start_program(root, &c);
            let mut check_args = agent;
            check_args.push("-version".into());
            list.push(PluginRunConfiguration {
                id: "agent-check".into(), name: "Echo Hot Reload: Check Agent".into(), program: check_program,
                args: check_args, cwd: Some(root.into()), ..Default::default()
            });
        } else {
            list.push(PluginRunConfiguration {
                id: "compile".into(), name: "Echo Hot Reload: Compile Updates (configure project first)".into(),
                program: "mvn".into(), args: vec!["-DskipTests".into(), "compile".into()],
                cwd: Some(root.into()), ..Default::default()
            });
        }
        Ok::<_, Error>(list)
    })();
    match result {
        Ok(list) => list,
        Err(e) => { host::log(openidea_plugin::LogLevel::Warn, &format!("Echo Hot Reload: {e}")); vec![] }
    }
}

fn check_start_program(root: &str, c: &Config) -> String {
    if c.engine == "hotswap" { hotswap::PROGRAM.to_owned() } else { host_program(root) }
}

/// check 直接运行时沿用中文提示作为返回值，不把原英文覆盖到 UI；原英文由提示函数记录到日志。
fn check_start_error(root: &str, c: &Config, error: Error) -> Error {
    let text = error.to_string();
    let hint = auto::run_start_error_hint(&text, &check_start_program(root, c));
    if hint.is_empty() { Error::Failed(text) } else { Error::Failed(hint.to_owned()) }
}

impl RunConfigurations for Integration {
    fn configurations(&mut self, root: &str) -> Vec<PluginRunConfiguration> {
        run_configuration_list(root)
    }
}

impl ExecutionConfigurations for Integration {
    fn execution_configurations(&mut self, project_root: &str) -> Vec<PluginExecutionConfiguration> {
        // 本地 SDK 的 PluginRunConfiguration 没有 debugger 字段；必须通过 ExecutionConfigurations
        // 显式声明 Java 调试器。@argfile 参数无法让宿主从源码推断调试器，且不硬编码 JDWP 端口。
        let debug_app = load(project_root).ok().flatten()
            .filter(|c| c.enabled && c.engine == "debug")
            .map(|_| Debugger::Launch { language: "java".into() });
        run_configuration_list(project_root).into_iter().map(|config| {
            let debugger = if config.id == "app" { debug_app.clone() } else { None };
            PluginExecutionConfiguration {
                launch: PluginLaunchConfiguration { config, env: Vec::new(), debugger },
                output_mode: OutputMode::Pipes,
            }
        }).collect()
    }
}

const VIEW_CSS: &str = r#"
*{box-sizing:border-box}body{margin:0;padding:14px;color:var(--openidea-fg);background:transparent;font:var(--openidea-font-size,13px)/1.45 var(--openidea-font-ui,system-ui,sans-serif)}
.actions{position:sticky;top:0;z-index:8;background:var(--openidea-bg,Canvas);padding:4px 0 6px;display:grid;grid-template-columns:1fr 1fr;gap:8px}
.panel{display:flex;flex-direction:column;gap:10px}
.head{display:flex;align-items:center;gap:10px;margin:0}
.mark{width:30px;height:30px;display:grid;place-items:center;border-radius:8px;background:var(--openidea-accent);color:var(--openidea-fg-on-accent);font-weight:750;font-size:14px}
h1{font-size:14px;line-height:1.2;margin:0;color:var(--openidea-fg-strong);font-weight:650}.sub{font-size:11px;color:var(--openidea-fg-muted);margin-top:2px}
.status{display:flex;align-items:center;gap:8px;border:1px solid var(--openidea-border);background:var(--openidea-bg-elevated);border-radius:8px;padding:8px 10px;min-width:0}
.status-dot{width:8px;height:8px;border-radius:50%;background:var(--openidea-fg-muted);flex:none}
.status.ok .status-dot{background:var(--openidea-success)}.status.busy .status-dot{background:var(--openidea-accent)}.status.warn .status-dot{background:var(--openidea-warning,var(--openidea-fg-muted))}.status.fail .status-dot{background:var(--openidea-danger)}
.status-copy{display:flex;flex-direction:column;gap:1px;min-width:0}.status-label{font-size:12px;font-weight:600;color:var(--openidea-fg-strong)}.status-detail{font-size:11px;color:var(--openidea-fg-muted);overflow-wrap:anywhere}.status-actions{margin-left:auto;display:flex;gap:4px;flex:none;align-items:center}.status-actions button{min-height:26px;padding:3px 8px;font-size:10px;flex:none}
.env-card{border:1px solid var(--openidea-border);border-radius:8px;background:var(--openidea-bg-elevated);overflow:hidden}
.env-row{display:flex;align-items:center;gap:8px;padding:6px 10px;min-height:32px;font-size:12px}.env-row+.env-row{border-top:1px solid var(--openidea-border)}
.env-k{width:46px;flex:none;color:var(--openidea-fg-muted);font-size:11px}.env-v{flex:1;min-width:0;display:flex;align-items:center;gap:6px;flex-wrap:wrap}.env-v strong{color:var(--openidea-fg-strong);font-weight:600;overflow-wrap:anywhere}
.section{margin-top:2px}.module-fold>summary{list-style:none;cursor:pointer}.module-fold>summary::-webkit-details-marker{display:none}.section-title{display:flex;align-items:baseline;justify-content:space-between;margin:0 1px 7px;color:var(--openidea-fg-strong);font-size:12px;font-weight:650}.count{font-size:11px;color:var(--openidea-fg-muted);font-weight:450}
.reload{border:1px solid var(--openidea-border);border-radius:8px;padding:8px 10px;font-size:11px;color:var(--openidea-fg-muted);background:var(--openidea-bg-elevated)}
.reload-main{display:flex;align-items:baseline;gap:8px;flex-wrap:wrap}.reload-title{font-weight:650;color:var(--openidea-fg-strong)}
.reload.ok{border-color:var(--openidea-success)}.reload.ok .reload-title{color:var(--openidea-success)}
.reload.fail{border-color:var(--openidea-danger)}.reload.fail .reload-title,.reload.fail .reload-detail{color:var(--openidea-danger)}
.reload-detail{min-width:0;overflow-wrap:anywhere}.reload-fail-detail{display:block;margin-top:4px;font-weight:550}
 .refresh-note{display:flex;gap:6px;align-items:center;padding:6px 10px;border:1px solid var(--openidea-border);border-radius:8px;font-size:11px;color:var(--openidea-fg-muted);background:var(--openidea-bg-elevated)}.refresh-label{color:var(--openidea-fg-strong);font-weight:600;flex:none}.refresh-legacy{border-color:var(--openidea-warning,var(--openidea-border))}.refresh-detail{font-size:10px;color:var(--openidea-fg-muted);padding:0 10px}.refresh-detail summary{cursor:pointer}.refresh-detail div{overflow-wrap:anywhere;padding:2px 0 4px}
.profile{display:flex;align-items:center;gap:8px;flex:1;min-width:0}.profile-copy{display:flex;align-items:baseline;gap:6px;flex:1;min-width:0;flex-wrap:wrap}.profile-label{font-size:10px;color:var(--openidea-fg-muted)}.profile-value{font-size:12px;color:var(--openidea-fg-strong);font-weight:650;overflow-wrap:anywhere}.profile-source{font-size:10px;color:var(--openidea-fg-muted)}
.profile-change{min-height:28px;padding:4px 8px;font-size:10px;flex:none}
.recent{font-size:10px;color:var(--openidea-fg-muted)}.recent-head{font-size:11px;color:var(--openidea-fg-strong);font-weight:600;margin-bottom:4px}.recent-list{border:1px solid var(--openidea-border);border-radius:8px;overflow:hidden;background:var(--openidea-bg-elevated)}.recent-row{display:flex;gap:8px;align-items:baseline;padding:5px 8px;border-top:1px solid var(--openidea-border);min-width:0}.recent-row:first-child{border-top:0}.recent-ok{color:var(--openidea-success);font-weight:600}.recent-fail{color:var(--openidea-danger);font-weight:600}.recent-time{white-space:nowrap}.recent-detail{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}.recent-empty{padding:7px 8px;color:var(--openidea-fg-muted)}
.notice{display:flex;align-items:center;gap:8px;border:1px solid var(--openidea-border);border-radius:8px;padding:7px 10px;font-size:11px;color:var(--openidea-fg-muted);background:var(--openidea-bg-elevated)}.notice>span{flex:1;min-width:0;overflow-wrap:anywhere}.notice.error{border-color:var(--openidea-danger);color:var(--openidea-danger)}.notice-action{min-height:26px;padding:3px 8px;font-size:10px;flex:none}
.compile-issues{border:1px solid var(--openidea-danger);border-radius:8px;padding:8px 10px;font-size:11px;background:var(--openidea-bg-elevated);display:flex;flex-direction:column;gap:6px}.compile-issues-head{display:flex;align-items:center;gap:8px;color:var(--openidea-danger);font-weight:650}.compile-issues-head span{flex:1;min-width:0;overflow-wrap:anywhere}.compile-issues ul{border:1px solid var(--openidea-border);border-radius:6px}.compile-issues li{min-height:26px;padding:4px 8px;gap:6px;color:var(--openidea-fg-muted)}.compile-issues .issue-module{color:var(--openidea-fg-strong);font-weight:600;overflow-wrap:anywhere}.compile-issues .issue-reason{overflow-wrap:anywhere}.compile-issues-actions{display:flex;gap:6px;flex-wrap:wrap}.compile-issues-actions button{min-height:26px;padding:3px 8px;font-size:10px}
.empty{display:flex;flex-direction:column;align-items:center;gap:6px;padding:18px 12px;border:1px dashed var(--openidea-border);border-radius:9px;color:var(--openidea-fg-muted);text-align:center}.empty strong{color:var(--openidea-fg-strong);font-size:13px}.empty-mark{display:grid;place-items:center;width:26px;height:26px;border-radius:7px;background:var(--openidea-bg-hover);color:var(--openidea-accent);font-weight:700;margin-bottom:2px}.compact{padding:12px}
button{min-height:32px;display:inline-flex;align-items:center;justify-content:center;gap:7px;border:1px solid var(--openidea-border);border-radius:8px;background:var(--openidea-bg-elevated);color:var(--openidea-fg);font:inherit;font-size:11px;padding:6px 10px;cursor:pointer;transition:background .14s,border-color .14s}button svg{width:14px;height:14px;flex:none;fill:none;stroke:currentColor;stroke-width:1.7;stroke-linecap:round;stroke-linejoin:round}button:hover{background:var(--openidea-bg-hover);border-color:var(--openidea-focus-ring)}button:focus-visible{outline:2px solid var(--openidea-focus-ring);outline-offset:2px}.panel button.primary{grid-column:1/-1;min-height:38px;border-color:transparent;background:var(--openidea-accent);color:var(--openidea-fg-on-accent);font-weight:650}.panel button.primary svg{fill:currentColor;stroke:none}.panel button.primary:hover:not(:disabled){background:var(--openidea-accent);color:var(--openidea-fg-on-accent);border-color:transparent;filter:brightness(1.06)}.panel button.primary:active:not(:disabled){background:var(--openidea-accent);color:var(--openidea-fg-on-accent);border-color:transparent;filter:brightness(.96)}.panel button.primary:disabled{background:var(--openidea-accent);color:var(--openidea-fg-on-accent);border-color:transparent;opacity:1;filter:brightness(.9);cursor:not-allowed}button.secondary{font-weight:550}button.secondary:hover{color:var(--openidea-fg-strong)}button.compile{grid-column:1/-1}
button.auto-toggle{grid-column:1/-1;justify-content:flex-start;min-height:34px;padding:6px 10px}button.auto-toggle svg{color:var(--openidea-fg-muted)}button.auto-toggle .button-state{margin-left:auto;padding:2px 8px;border:1px solid var(--openidea-border);border-radius:999px;color:var(--openidea-fg-muted);font-size:10px}button.auto-toggle.active{border-color:var(--openidea-success)}button.auto-toggle.active svg,button.auto-toggle.active .button-state{color:var(--openidea-success)}button.auto-toggle.active .button-state{border-color:var(--openidea-success)}
button:active:not(:disabled){transform:translateY(1px);background:var(--openidea-bg-hover);border-color:var(--openidea-focus-ring)}button:disabled{opacity:.62;cursor:not-allowed}button.busy{cursor:progress}button.busy::after{content:"";width:10px;height:10px;border:1.5px solid currentColor;border-right-color:transparent;border-radius:50%;animation:echo-spin .8s linear infinite;flex:none}button.auto-toggle.busy .button-state{margin-left:auto}@keyframes echo-spin{to{transform:rotate(360deg)}}@media (prefers-reduced-motion:reduce){button{transition:none}button:active:not(:disabled){transform:none}button.busy::after{animation:none}}
.advanced{border:1px solid var(--openidea-border);border-radius:8px;background:var(--openidea-bg-elevated);font-size:11px}.advanced summary{cursor:pointer;padding:7px 10px;color:var(--openidea-fg-muted);font-weight:550}.advanced-actions{display:flex;flex-wrap:wrap;gap:6px;padding:0 10px 8px}.advanced-actions button{min-height:27px;padding:3px 8px;font-size:10px}
.space{flex:1}.quiet{color:var(--openidea-fg-muted)}.danger{color:var(--openidea-danger)}
.list-tools{position:sticky;top:52px;z-index:7;background:var(--openidea-bg,Canvas);display:flex;gap:6px;align-items:center;margin-bottom:8px;flex-wrap:wrap;padding:2px 0}
.list-tools input[type=search]{flex:1;min-width:140px;min-height:30px;padding:5px 8px;border:1px solid var(--openidea-border);border-radius:7px;background:var(--openidea-bg-elevated);color:var(--openidea-fg);font:inherit;font-size:11px}
.list-tools input[type=search]:focus{outline:2px solid var(--openidea-focus-ring);outline-offset:1px}
.module-check{display:flex;align-items:center;gap:3px;flex:none;font-size:10px;color:var(--openidea-fg-muted);cursor:pointer}.module-check input{margin:0;accent-color:var(--openidea-accent);cursor:pointer}
li .module-check{margin-right:1px}.batch-btn{min-height:28px;padding:4px 8px;font-size:10px}.list-more{width:100%;margin-top:8px;min-height:30px;font-size:10px}
ul{list-style:none;padding:0;margin:0;border:1px solid var(--openidea-border);border-radius:8px;overflow:hidden}li{display:flex;align-items:center;gap:8px;padding:6px 8px 6px 10px;min-height:38px;background:var(--openidea-bg-elevated)}li+li{border-top:1px solid var(--openidea-border)}li.disabled{opacity:.72}.module-dot{width:7px;height:7px;border-radius:2px;background:var(--openidea-accent);flex:none}li.disabled .module-dot{background:var(--openidea-fg-muted)}.module-info{min-width:0;display:flex;flex:1;flex-direction:column;gap:1px}.module-name{font-size:12px;color:var(--openidea-fg-strong);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}.module-path{font:10px var(--openidea-font-mono,monospace);color:var(--openidea-fg-muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}.module-state{font-size:9px;color:var(--openidea-success);white-space:nowrap}li.disabled .module-state{color:var(--openidea-fg-muted)}button.module-toggle{padding:4px 8px;min-height:26px;min-width:46px;font-size:10px;color:var(--openidea-fg-muted)}li.enabled button.module-toggle{color:var(--openidea-danger)}li.disabled button.module-toggle{color:var(--openidea-success)}
"#;

const MODULE_JS: &str = r#"
(function(){
  var list=document.getElementById('module-list');
  if(!list)return;
  var search=document.getElementById('module-search');
  var more=document.getElementById('module-collapse');
  var all=document.getElementById('module-all');
  var boxes=function(){return Array.prototype.slice.call(list.querySelectorAll('input[data-select]'));};
  var expanded=false;
  var limit=8;
  function syncAll(){if(all)all.checked=boxes().length>0 && boxes().every(function(b){return b.checked;});}
  function apply(){
    var q=(search&&search.value||'').trim().toLowerCase();
    var items=Array.prototype.slice.call(list.children);
    var shown=0;
    items.forEach(function(li){
      var match=!q || (li.getAttribute('data-search')||'').indexOf(q)>=0;
      var visible=match;
      if(match){shown++; if(!expanded && shown>limit) visible=false;}
      li.style.display=visible?'':'none';
    });
    if(more){
      more.style.display=shown>limit?'':'none';
      more.textContent=expanded?'收起（仅显示前 '+limit+' 项）':'展开全部（'+shown+'）';
    }
  }
  if(search)search.addEventListener('input',function(){if(search.value.trim())expanded=true;apply();});
  if(more)more.addEventListener('click',function(){expanded=!expanded;apply();});
  if(all)all.addEventListener('change',function(){boxes().forEach(function(b){b.checked=all.checked;});});
  boxes().forEach(function(b){b.addEventListener('change',syncAll);});
  document.querySelectorAll('[data-batch]').forEach(function(btn){
    btn.addEventListener('click',function(){
      var paths=boxes().filter(function(b){return b.checked;}).map(function(b){return b.getAttribute('data-select');});
      if(!paths.length)return;
      window.openidea.postMessage(JSON.stringify({action:'module-batch',enabled:btn.getAttribute('data-batch')==='on',modules:paths}));
    });
  });
  apply();
})();
"#;

const PANEL_JS: &str = r#"
(function(){
  if(!window.openidea)window.openidea={};
  function post(action){if(typeof window.openidea.postMessage==='function')window.openidea.postMessage(JSON.stringify({action:action}));}
  function activate(b,action){
    if(b.disabled)return;
    if(action==='run'||action==='compile'){
      b.disabled=true;b.classList.add('busy');b.setAttribute('aria-busy','true');
    }else if(action==='auto-toggle'){
      if(b.dataset.pending==='1')return;
      b.dataset.pending='1';b.classList.add('busy');b.setAttribute('aria-busy','true');
      var state=b.querySelector('.button-state');if(state)state.textContent='处理中';
    }else if(action==='resync-state'||action==='refresh-status'||action==='compile-check'||action==='compile-repair'){
      if(b.dataset.pending==='1')return;
      b.dataset.pending='1';b.classList.add('busy');b.setAttribute('aria-busy','true');
    }
    post(action);
  }
  document.querySelectorAll('[data-action]').forEach(function(b){
    var action=b.dataset.action;
    var run=function(){activate(b,action);};
    b.addEventListener('click',function(e){if(e.defaultPrevented)return;run();});
    b.addEventListener('keydown',function(e){
      if(e.key==='Enter'||e.key===' '||e.key==='Spacebar'){
        e.preventDefault();
        if(e.repeat)return;
        run();
      }
    });
  });
  document.querySelectorAll('[data-module]').forEach(function(b){b.addEventListener('click',function(){if(typeof window.openidea.postMessage==='function')window.openidea.postMessage(JSON.stringify({action:'module-toggle',module:b.dataset.module}));});});
  if(typeof window.openidea.onThemeChange==='function')window.openidea.onThemeChange(function(){});
})();
"#;

fn engine_label(engine: &str) -> &'static str {
    match engine {
        "echo" => "内置 Echo 热更新",
        "debug" => "Debug 宿主重定义",
        "hotswap" => "HotSwapAgent",
        "jrebel" => "JRebel（可选引擎）",
        _ => "未知引擎",
    }
}

/// 状态点只反映可观察事实：配置/禁用、编译中、Agent 状态文件、自动编译开关。
fn panel_status(root: &str, config: Option<&Config>, auto_enabled: bool) -> (String, String, String) {
    let Some(c) = config else {
        return ("idle".into(), "未初始化".into(), "尚未配置热更新".into());
    };
    if !c.enabled {
        return ("idle".into(), "已禁用".into(), "当前项目已禁用热更新".into());
    }
    if auto::tracking_unverified(root) {
        let hint = match redefined::running_agent_pid(root) {
            Some(pid) => format!("点「重新同步」确认本地状态；检测到旧进程 PID {pid} 仍在运行"),
            None => "点「重新同步」确认本地状态（不会停止进程）".into(),
        };
        return ("warn".into(), "上次状态未确认".into(), hint);
    }
    if let Ok(Some(failure)) = auto::run_failure_detail(root) {
        return (
            "fail".into(),
            "启动失败".into(),
            format!("{} · {}", engine_label(&c.engine), failure),
        );
    }
    let auto = auto::view_status(root).unwrap_or_else(|_| "自动编译状态未知".into());
    let (primary, rest) = auto.split_once(" · ").unwrap_or((auto.as_str(), ""));
    let compact_detail = |rest: &str| if rest.is_empty() { engine_label(&c.engine).to_owned() } else { format!("{} · {}", engine_label(&c.engine), rest) };
    // 只有准备启动（请求/打包）与编译中才显示忙碌；稳定运行不再一直转圈。
    if matches!(primary, "编译中" | "运行请求中" | "打包中" | "正在重启服务") {
        return ("busy".into(), primary.to_owned(), compact_detail(rest));
    }
    if primary == "运行中" {
        return ("ok".into(), "运行中".into(), compact_detail(rest));
    }
    let detail = format!("{} · {}", engine_label(&c.engine), auto);
    if c.engine == "echo" || c.engine == "debug" {
        let (tone, label) = match redefined::agent_presence(root) {
            redefined::AgentPresence::Running => ("ok", "Agent 最近状态正常"),
            redefined::AgentPresence::Reloaded => ("ok", "全部成功：类已热更新"),
            redefined::AgentPresence::Partial => ("warn", "部分成功：部分类已热更新，其余需修复或重启"),
            redefined::AgentPresence::RestartRequired => ("warn", "需要重启服务：结构变更不支持热更新"),
            redefined::AgentPresence::Legacy => {
                if echo::prefers_builtin(root) {
                    ("warn", "已选内置 Agent · 请重载插件并重启服务")
                } else {
                    ("warn", "Agent 版本过旧")
                }
            }
            redefined::AgentPresence::Failed => ("warn", "Agent 最近操作失败"),
            redefined::AgentPresence::Stopped => ("idle", "Agent 已停止"),
            redefined::AgentPresence::Invalid => ("warn", "Agent 状态异常"),
            redefined::AgentPresence::Missing => ("idle", "未检测到 Agent"),
        };
        return (tone.into(), label.into(), detail);
    }
    if auto_enabled { ("ok".into(), "自动编译已开启".into(), detail) } else { ("idle".into(), "自动编译已暂停".into(), detail) }
}

fn ui_action_for(text: &str) -> Option<(&'static str, &'static str)> {
    if text.contains("版本过旧") || text.contains("使用内置 Agent") {
        Some(("use-builtin-agent", "使用内置 Agent"))
    } else if text.contains("设置") || text.contains("Settings") || text.contains("echoAgentJar") || text.contains("hotswapJbr") || text.contains("agentLibrary") || text.contains("Agent JAR") {
        Some(("open-settings", "打开设置"))
    } else if text.contains("刷新 Spring") {
        Some(("refresh-spring", "刷新 Spring"))
    } else if text.contains("Fat Jar") || text.contains("打包") {
        Some(("run", "重新运行"))
    } else if text.contains("编译") {
        Some(("compile", "重新编译"))
    } else if text.contains("初始化") || text.contains("配置") {
        Some(("setup", "初始化项目"))
    } else if text.contains("重载") {
        Some(("reload-status", "查看记录"))
    } else {
        None
    }
}

fn failure_actions(text: &str) -> Vec<openidea_plugin::NotificationAction> {
    let action = ui_action_for(text).unwrap_or(("reload-status", "查看记录"));
    vec![openidea_plugin::NotificationAction::new(action.1, action.0)]
}

fn notify_failure(text: &str) {
    let body = if text.contains("设置") || text.contains("Settings") || text.contains("echoAgentJar") || text.contains("hotswapJbr") || text.contains("agentLibrary") || text.contains("Agent JAR") {
        "打开设置补全路径后重试。"
    } else if text.contains("Spring") {
        "检查 Agent 状态后重试。"
    } else if text.contains("编译") {
        "查看 Run 输出后重试。"
    } else if text.contains("初始化") || text.contains("配置") {
        "完成初始化后重试。"
    } else {
        "查看面板详情后重试。"
    };
    let actions = failure_actions(text);
    let _ = host::notify_with_actions(openidea_plugin::NotificationLevel::Error, "Echo Hot Reload", body, &actions);
}

/// 顶部常驻生效状态 + 最近重载列表。只有 debug 引擎有宿主重定义记录；其他引擎只显示真实编译状态。
fn reload_panel(root: &str, config: Option<&Config>) -> Result<(String, String, String), Error> {
    let Some(c) = config.filter(|c| c.enabled && c.engine == "debug") else {
        let detail = match config {
            Some(c) => format!("{} · {}", engine_label(&c.engine), auto::view_status(root)?),
            None => "初始化后可查看编译与重载状态".to_owned(),
        };
        let history = if config.is_some() {
            r#"<div class="recent"><div class="recent-head">最近重载记录</div><div class="recent-list"><div class="recent-empty">暂无重载记录</div></div></div>"#.to_owned()
        } else { String::new() };
        return Ok((
            format!("<div class=\"reload\"><div class=\"reload-main\"><span class=\"reload-title\">生效状态</span><span class=\"reload-detail\">{}</span></div></div>", html_escape(&detail)),
            history,
            String::new(),
        ));
    };
    let _ = c;
    let run_failed = matches!(auto::run_failure_detail(root), Ok(Some(_)));
    if run_failed {
        return Ok((
            r#"<div class="reload"><div class="reload-main"><span class="reload-title">生效状态</span><span class="reload-detail">运行服务启动失败，旧重定义与刷新回执暂不展示；请查看 Debug 控制台后重试。</span></div></div>"#.to_owned(),
            r#"<div class="recent"><div class="recent-head">最近重载记录</div><div class="recent-list"><div class="recent-empty">启动失败，暂不展示旧记录</div></div></div>"#.to_owned(),
            String::new(),
        ));
    }
    let list = redefined::recent(root)?;
    let session_text = |s: &str| if s.trim().is_empty() { "（未知会话）".to_owned() } else { s.trim().to_owned() };
    let banner = match list.first() {
        None => r#"<div class="reload"><div class="reload-main"><span class="reload-title">生效状态</span><span class="reload-detail">尚未收到宿主类重定义事件</span></div></div>"#.to_owned(),
        Some(r) => {
            let time = html_escape(&auto::compile_time_text(Some(r.at)));
            let session = html_escape(&session_text(&r.session));
            if let Some(error) = &r.error {
                format!(r#"<div class="reload fail"><div class="reload-main"><span class="reload-title">最近类重定义失败</span><span class="reload-detail">{time} · 会话 {session}</span></div><span class="reload-detail reload-fail-detail">{}</span></div>"#, html_escape(error))
            } else {
                format!(r#"<div class="reload ok"><div class="reload-main"><span class="reload-title">最近类重定义生效 · {} 个类</span><span class="reload-detail">{time} · 会话 {session}</span></div></div>"#, r.classes)
            }
        }
    };
    let legacy = redefined::legacy_protocol(root);
    let refresh_html = if let Some((uuid, raw)) = legacy {
        let prefers_builtin = echo::prefers_builtin(root);
        let action = if prefers_builtin {
            r#"<button type="button" class="secondary notice-action" data-action="restore-agent">恢复原设置</button>"#
        } else {
            r#"<button type="button" class="secondary notice-action" data-action="use-builtin-agent">使用内置 Agent</button>"#
        };
        let legacy_text = if prefers_builtin { "等待重启" } else { "Agent 版本过旧" };
        let manual = echo::manual_jar_path();
        let pid_detail = redefined::running_agent_pid(root)
            .map(|pid| format!("；旧进程 PID：{pid}"))
            .unwrap_or_default();
        let path_detail = if manual.is_empty() { String::new() } else { format!("；原手选路径：{}", html_escape(&manual)) };
        format!(
            r#"<div class="refresh-note refresh-legacy"><span class="refresh-label">Spring 刷新</span><span>{legacy_text}</span>{action}</div><details class="refresh-detail"><summary>详情</summary><div>UUID：{}；原始错误：{}{}{}</div></details>"#,
            html_escape(&uuid), html_escape(&raw), pid_detail, path_detail
        )
    } else {
        let refresh = redefined::refresh_note(root);
        if echo::prefers_builtin(root) {
            let shown = if refresh.is_empty() { "已选内置 Agent · 已生效".to_owned() } else { refresh };
            let manual = echo::manual_jar_path();
            let path_detail = if manual.is_empty() { String::new() } else { format!("<details class=\"refresh-detail\"><summary>详情</summary><div>原手选路径：{}</div></details>", html_escape(&manual)) };
            format!(r#"<div class="refresh-note"><span class="refresh-label">Spring 刷新</span><span>{}</span><button type="button" class="secondary notice-action" data-action="restore-agent">恢复原设置</button></div>{path_detail}"#, html_escape(&shown))
        } else if refresh.is_empty() {
            String::new()
        } else {
            format!(r#"<div class="refresh-note"><span class="refresh-label">Spring 刷新</span><span>{}</span></div>"#, html_escape(&refresh))
        }
    };
    let rows = if list.is_empty() {
        r#"<div class="recent-empty">暂无重载记录</div>"#.to_owned()
    } else {
        list.iter().map(|r| {
            let (cls, label) = if r.error.is_some() { ("recent-fail", "失败") } else { ("recent-ok", "成功") };
            let detail = match &r.error { Some(e) => e.clone(), None => format!("{} 个类", r.classes) };
            format!(r#"<div class="recent-row"><span class="{cls}">{label}</span><span class="recent-time">{}</span><span>会话 {}</span><span class="recent-detail" title="{}">{}</span></div>"#, html_escape(&auto::compile_time_text(Some(r.at))), html_escape(&session_text(&r.session)), html_escape(&detail), html_escape(&detail))
        }).collect::<String>()
    };
    let history = format!(r#"<div class="recent"><div class="recent-head">最近重载记录（{}）</div><div class="recent-list">{rows}</div></div>"#, list.len());
    Ok((banner, history, refresh_html))
}

impl Views for Integration {
    fn render(&mut self, view: &str, _viewport: Option<openidea_plugin::views::Viewport>, ctx: &Invocation) -> Result<View, Error> {
        if view != "modules" { return Ok(View::message("未知的 Echo Hot Reload 视图")); }
        let Some(project) = ctx.project() else { return Ok(View::message("打开项目以管理热更新模块")); };
        let root = project.root()?;
        let config = load(&root)?;
        if config.is_some() {
            let _ = auto::refresh_context(&root);
        }
        let count = config.as_ref().map(|c| c.modules.len()).unwrap_or(0);
        let active_count = config.as_ref().map(|c| c.modules.iter().filter(|m| m.enabled).count()).unwrap_or(0);
        let activity = auto::view_activity(&root).unwrap_or_default();
        let auto_enabled = config.as_ref().is_some_and(|c| c.enabled) && activity.auto_enabled;
        let compile_issues = auto::issues(&root).unwrap_or_default();
        let (tone, label, detail) = panel_status(&root, config.as_ref(), auto_enabled);
        // 状态卡已显示同一句等待提示时，不再重复渲染下方通知条。
        let notice = ui_message_banner_except(&root, &label);
        let compile_issues_html = if compile_issues.is_empty() {
            String::new()
        } else {
            let rows = compile_issues.iter().map(|issue| {
                let name = if issue.module.is_empty() { "根模块".to_owned() } else { issue.module.clone() };
                format!(
                    r#"<li><span class="issue-module">{}</span><span class="issue-reason">{} · {}</span></li>"#,
                    html_escape(&name), html_escape(&issue.reason), html_escape(&issue.classes)
                )
            }).collect::<String>();
            format!(
                r#"<section class="compile-issues"><div class="compile-issues-head"><span>编译产物异常（{}）</span><button type="button" class="secondary notice-action" data-action="compile-repair">一键修复</button></div><ul>{rows}</ul><div class="compile-issues-actions"><button type="button" class="secondary notice-action" data-action="compile-check">检查编译产物</button></div></section>"#,
                compile_issues.len()
            )
        };
        let (reload_banner, history_html, refresh_html) = reload_panel(&root, config.as_ref())?;
        let modules = config.as_ref().map(|c| c.modules.iter().map(|m| {
            let name = if m.path.is_empty() { "项目根目录" } else { &m.path };
            let action = if m.enabled { "停用" } else { "启用" };
            let state = if m.enabled { "已启用" } else { "已停用" };
            let search = format!("{} {} {}", name, m.path, m.classes.join(" ")).to_lowercase();
            let classes = m.classes.join(", ");
            format!("<li class=\"{}\" data-search=\"{}\"><label class=\"module-check\" title=\"勾选以批量操作\"><input type=\"checkbox\" data-select=\"{}\" aria-label=\"选择 {}\"></label><span class=\"module-dot\"></span><span class=\"module-info\"><span class=\"module-name\">{}</span><span class=\"module-path\">{}</span></span><span class=\"module-state\">{}</span><button type=\"button\" class=\"module-toggle\" data-module=\"{}\" aria-pressed=\"{}\" aria-label=\"{} {}\">{}</button></li>", if m.enabled { "enabled" } else { "disabled" }, html_escape(&search), html_escape(&m.path), html_escape(name), html_escape(name), html_escape(&classes), state, html_escape(&m.path), m.enabled, action, html_escape(name), action)
        }).collect::<String>()).unwrap_or_default();
        let profile_html = if let Some(c) = config.as_ref() {
            let selection = effective_profile(&root, c);
            let shown = if selection.value.is_empty() { "未指定".to_owned() } else { selection.value };
            format!(r#"<div class="env-row"><span class="env-k">环境</span><div class="env-v"><div class="profile"><div class="profile-copy"><span class="profile-label">Spring Profile</span><strong class="profile-value">{}</strong><span class="profile-source">{}</span></div><button type="button" class="secondary profile-change" data-action="profile-select">切换</button></div></div></div>"#, html_escape(&shown), html_escape(selection.source.label()))
        } else { String::new() };
        let env_html = if let Some(c) = config.as_ref() {
            let refresh_button = if c.enabled && c.engine == "debug" && redefined::legacy_protocol(&root).is_none() {
                r#"<button type="button" class="primary notice-action" data-action="switch-echo">一键切换 Echo</button><button type="button" class="secondary" data-action="refresh-spring">刷新 Spring（当前 Agent）</button>"#.to_owned()
            } else { String::new() };
            let jbr_badge = if matches!(c.engine.as_str(), "echo" | "debug") && is_jbr_java(&java_program(&root)) {
                " · JBR 增强热更"
            } else { "" };
            format!(r#"<section class="env"><div class="env-card"><div class="env-row"><span class="env-k">模块</span><div class="env-v"><strong>{active_count}/{count} 已启用</strong></div></div>{profile_html}<div class="env-row"><span class="env-k">引擎</span><div class="env-v"><strong>{}{jbr_badge}</strong>{refresh_button}</div></div></div></section>"#, html_escape(engine_label(&c.engine)))
        } else { String::new() };
        let collapse_button = if count > 8 {
            r#"<button type="button" id="module-collapse" class="secondary list-more">展开全部</button>"#
        } else { "" };
        let list_html = if count > 0 {
            format!("<div class=\"list-tools\"><input id=\"module-search\" type=\"search\" placeholder=\"搜索模块名或路径\" aria-label=\"搜索热部署模块\"><label class=\"module-check\"><input id=\"module-all\" type=\"checkbox\"><span>全选</span></label><button type=\"button\" class=\"batch-btn\" data-batch=\"on\">批量启用</button><button type=\"button\" class=\"batch-btn\" data-batch=\"off\">批量停用</button></div><ul id=\"module-list\">{modules}</ul>{collapse_button}")
        } else { String::new() };
        let empty = if config.is_none() { "<div class=\"empty\"><span class=\"empty-mark\">E</span><strong>尚未配置项目</strong><span>自动发现模块与项目 JDK 后生成热更新配置</span><button type=\"button\" data-action=\"setup\" class=\"primary\">初始化项目</button></div>" } else if count == 0 { "<div class=\"empty compact\">没有已选热部署模块</div>" } else { "" };
        let initialized = config.is_some();
        let actions = if initialized {
            // 仅准备启动（请求/打包）与编译中忙碌；稳定运行不转圈。
            let run_busy = activity.run_requested || activity.packaging;
            let compile_busy = activity.compiling;
            let auto_busy = activity.compiling || activity.packaging;
            let run_class = if run_busy { "primary run busy" } else { "primary run" };
            let compile_class = if compile_busy { "secondary compile busy" } else { "secondary compile" };
            let run_disabled = if run_busy { " disabled aria-busy=\"true\"" } else if activity.running { " disabled" } else { "" };
            let compile_disabled = if compile_busy { " disabled aria-busy=\"true\"" } else { "" };
            let run_label = if activity.run_requested { "启动中" } else if activity.packaging { "打包中" } else if activity.running { "运行中" } else { "运行服务" };
            let compile_label = if compile_busy { "编译中" } else { "编译更新" };
            let auto_class = format!("auto-toggle{}{}", if auto_enabled { " active" } else { "" }, if auto_busy { " busy" } else { "" });
            format!(r#"<div class="actions"><button type="button" data-action="run" class="{run_class}"{run_disabled}><svg aria-hidden="true" viewBox="0 0 20 20"><path d="M6 3.8c0-.8.9-1.3 1.6-.9l9 5.2a2.2 2.2 0 0 1 0 3.8l-9 5.2c-.7.4-1.6-.1-1.6-.9z"/></svg><span>{run_label}</span></button><button type="button" data-action="compile" class="{compile_class}"{compile_disabled}><svg aria-hidden="true" viewBox="0 0 20 20"><path d="M4 4.5h12M4 8h8M4 11.5h10M4 15h6"/><path d="m13 14 2 2 3-4"/></svg><span>{compile_label}</span></button><button type="button" data-action="auto-toggle" class="{auto_class}" aria-pressed="{auto_enabled}" aria-busy="{auto_busy}"><svg aria-hidden="true" viewBox="0 0 20 20"><path d="M11.5 2.5 4.5 11h4l-.5 6.5 7.5-9h-4z"/></svg><span>自动编译</span><span class="button-state">{}</span></button></div>"#,
                if auto_enabled { "已开启" } else { "已暂停" })
        } else { String::new() };
        let engine_button = match config.as_ref().map(|c| c.engine.as_str()) {
            Some("echo") => "<button type=\"button\" data-action=\"engine-select\" class=\"secondary\">切换回 Debug 引擎（旧）</button>",
            Some("debug") => "<button type=\"button\" data-action=\"engine-select\" class=\"secondary\">切换到内置 Echo（推荐）</button>",
            Some(_) => "<button type=\"button\" data-action=\"engine-select\" class=\"secondary\">切换到内置 Echo（推荐）</button>",
            None => "",
        };
        let resync_button = if config.is_some() {
            r#"<button type="button" class="secondary status-resync" data-action="resync-state" title="清除本地卡住的请求/忙态并重读状态文件；不会停止正在运行的进程">重新同步</button>"#
        } else { "" };
        let restart_button = if config.is_some() && matches!(redefined::agent_presence(&root), redefined::AgentPresence::RestartRequired) {
            r#"<button type="button" class="primary status-restart" data-action="restart-service" title="结构变更需要重启服务；点击后停止当前服务并重新启动">重启服务</button>"#
        } else { "" };
        let advanced = if initialized {
            format!(r#"<details class="advanced"><summary>高级配置</summary><div class="advanced-actions"><button type="button" data-action="setup" class="secondary">配置模块</button><button type="button" data-action="configure" class="secondary">编辑配置</button><button type="button" data-action="compile-check" class="secondary">检查编译产物</button>{engine_button}<button type="button" data-action="reload-status" class="secondary">查看重载记录</button><button type="button" data-action="open-settings" class="secondary">打开设置</button><button type="button" data-action="reset" class="quiet danger">重置配置</button></div></details>"#)
        } else {
            r#"<details class="advanced"><summary>高级配置</summary><div class="advanced-actions"><button type="button" data-action="open-settings" class="secondary">打开设置</button></div></details>"#.to_owned()
        };
        let html = format!(r#"<!doctype html><html><head><meta charset="utf-8"><style>{view_css}</style></head><body><main class="panel"><header class="head"><div class="mark">E</div><div><h1>Echo Hot Reload</h1><div class="sub">Java 热更新</div></div></header><div class="status {tone}"><span class="status-dot"></span><div class="status-copy"><span class="status-label">{label}</span><span class="status-detail">{detail}</span></div><div class="status-actions">{restart_button}<button type="button" class="secondary status-refresh" data-action="refresh-status" title="重新读取状态文件">刷新状态</button>{resync_button}</div></div>{notice}{compile_issues_html}{env_html}{actions}{reload_banner}{refresh_html}{history_html}<section class="section"><details class="module-fold" open><summary class="section-title"><span>热部署模块</span><span class="count">{active_count}/{count} 已启用</span></summary>{list_html}{empty}</details></section>{advanced}</main><script>{panel_js}</script><script>{module_js}</script></body></html>"#, view_css=VIEW_CSS, panel_js=PANEL_JS, module_js=MODULE_JS, tone=tone, label=html_escape(&label), detail=html_escape(&detail), restart_button=restart_button, resync_button=resync_button, notice=notice, compile_issues_html=compile_issues_html, env_html=env_html, actions=actions, reload_banner=reload_banner, refresh_html=refresh_html, history_html=history_html, active_count=active_count, count=count, list_html=list_html, empty=empty, advanced=advanced);
        Ok(View::new(Body::Html(html)))
    }

    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view == "modules" {
            if let ViewEvent::Message(message) = event {
                let parsed = serde_json::from_str::<serde_json::Value>(&message).ok();
                let action = parsed.as_ref().and_then(|v| v.get("action").and_then(|s| s.as_str()).map(str::to_owned));
                if let Some(id) = action {
                    if id == "refresh-status" {
                        if let Some(root) = ctx.project().and_then(|p| p.root().ok()) {
                            match load(&root) {
                                Ok(Some(_)) => { let _ = auto::refresh_status(&root); }
                                _ => auto::clear_window_status(),
                            }
                        }
                        host::refresh_view("modules");
                        return Ok(());
                    }
                    let result: Result<Option<String>, Error> = if id == "module-toggle" {
                        match parsed.as_ref().and_then(|v| v.get("module")).and_then(|v| v.as_str()) {
                            Some(path) => toggle_module(ctx, path),
                            None => Err("模块路径无效".into()),
                        }
                    } else if id == "module-batch" {
                        let enabled = parsed.as_ref().and_then(|v| v.get("enabled")).and_then(|v| v.as_bool());
                        let modules: Vec<String> = parsed.as_ref().and_then(|v| v.get("modules")).and_then(|v| v.as_array())
                            .map(|list| list.iter().filter_map(|v| v.as_str()).map(str::to_owned).collect()).unwrap_or_default();
                        if modules.is_empty() {
                            Err("请先勾选要操作的模块".into())
                        } else if let Some(enabled) = enabled {
                            batch_toggle(ctx, &modules, enabled).map(|changed| Some(if changed == 0 {
                                "所选模块状态未变化".to_owned()
                            } else {
                                format!("已{} {} 个模块，映射已同步。需要重启服务才能应用模块范围变化。", if enabled { "启用" } else { "停用" }, changed)
                            }))
                        } else {
                            Err("批量操作参数无效".into())
                        }
                    } else if id == "resync-state" {
                        match ctx.project().and_then(|p| p.root().ok()) {
                            Some(root) => auto::resync(&root).map(Some),
                            None => Err("请先打开项目".into()),
                        }
                    } else if matches!(id.as_str(), "run" | "restart-service" | "compile" | "compile-check" | "compile-repair" | "auto-toggle" | "setup" | "configure" | "reset" | "engine-select" | "switch-echo" | "reload-status" | "refresh-spring" | "use-builtin-agent" | "restore-agent" | "profile-select" | "open-settings") {
                        <Self as Plugin>::run_command(self, &id, ctx, None)
                    } else {
                        Ok(None)
                    };
                    let root = ctx.project().and_then(|p| p.root().ok());
                    match result {
                        Ok(message) => {
                            if let Some(root) = root.as_deref() {
                                match message.as_deref() {
                                    Some(text) => set_ui_message(root, "info", text),
                                    None => clear_ui_message(root),
                                }
                            }
                            // 成功结果留在面板提示中，不再额外弹 Toast，避免与事件通知重复。
                        }
                        // 用户主动取消选择/输入不算错误，不覆盖之前的反馈。
                        Err(Error::Cancelled) => {}
                        Err(error) => {
                            let text = error.to_string();
                            if let Some(root) = root.as_deref() { set_ui_message(root, "error", &text); }
                            notify_failure(&text);
                        }
                    }
                }
                host::refresh_view("modules");
            }
        }
        Ok(())
    }
}

register_plugin!(Integration, execution_configurations, views);

fn toggle_module(ctx: &Invocation, path: &str) -> Result<Option<String>, Error> {
    let project = ctx.project().ok_or("请先打开项目")?;
    let root = project.root()?;
    let mut config = load(&root)?.ok_or("请先初始化项目配置")?;
    let Some(index) = config.modules.iter().position(|m| m.path == path) else {
        return Err("找不到该模块，请重新初始化项目配置".into());
    };
    config.modules[index].enabled = !config.modules[index].enabled;
    if !config.modules.iter().any(|m| m.enabled) {
        config.modules[index].enabled = true;
        return Err("至少保留一个已启用的热部署模块".into());
    }
    validate(&config)?;
    generate(&project, &config)?;
    save(&root, &config)?;
    Ok(Some("模块状态已更新，映射已同步。需重启服务才能应用模块范围变化。".into()))
}

/// 批量启用/停用指定模块；至少保留一个启用项，保存前先校验并生成映射。
fn batch_toggle(ctx: &Invocation, paths: &[String], enabled: bool) -> Result<usize, Error> {
    let project = ctx.project().ok_or("请先打开项目")?;
    let root = project.root()?;
    let mut config = load(&root)?.ok_or("请先初始化项目配置")?;
    let mut changed = 0;
    for module in &mut config.modules {
        if paths.iter().any(|path| path == &module.path) && module.enabled != enabled {
            module.enabled = enabled;
            changed += 1;
        }
    }
    if changed == 0 {
        return Ok(0);
    }
    if !config.modules.iter().any(|m| m.enabled) {
        return Err("至少保留一个已启用的热部署模块".into());
    }
    validate(&config)?;
    generate(&project, &config)?;
    save(&root, &config)?;
    Ok(changed)
}
#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;
    use openidea_plugin::ContextValue;

    #[test]
    fn tools_menus_do_not_use_context_only_submenu() {
        let manifest: toml::Value = toml::from_str(include_str!("../plugin.toml")).unwrap();
        let contributes = &manifest["contributes"];
        let commands = contributes["commands"].as_array().unwrap();
        let menus = contributes["menus"].as_array().unwrap();
        assert_eq!(menus.len(), 21);
        for menu in menus {
            assert!(matches!(menu["menu"].as_str(), Some("tools" | "mainToolbar")));
            assert!(menu.get("submenu").is_none(), "OpenIDEA only supports submenu for context menus");
            assert!(commands.iter().any(|c| c["id"] == menu["command"]));
        }
        let schema: serde_json::Value = serde_json::from_str(include_str!("../settings.schema.json")).unwrap();
        assert_eq!(schema["properties"]["agentLibrary"]["type"], "string");
    }

    #[test]
    fn is_jbr_java_prefers_release_file_over_directory_name() {
        let mock = MockHost::install().with_capabilities(&["fs.read:D:/my-jbr-backup", "fs.read:D:/dev/jbr-17"]);
        mock.add_external_file("D:/my-jbr-backup/jdk17/release", "IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"17.0.10\"\n");
        mock.add_external_file("D:/dev/jbr-17/release", "IMPLEMENTOR=\"JetBrains s.r.o.\"\nIMPLEMENTOR_VERSION=\"JBR-17.0.14\"\n");
        assert!(!is_jbr_java("D:/my-jbr-backup/jdk17/bin/java.exe"), "release 文件表明非 JBR 时不得误判");
        assert!(is_jbr_java("D:/dev/jbr-17/bin/java.exe"), "真实 JBR release 文件应识别为 true");
        assert!(!is_jbr_java("java"));
    }

    #[test]
    fn manifest_and_icons_provide_three_distinct_svg_toolbar_buttons() {
        let manifest: toml::Value = toml::from_str(include_str!("../plugin.toml")).unwrap();
        assert_eq!(manifest["version"].as_str(), Some("0.23.2"));
        assert!(manifest["description"].as_str().is_some_and(|d| d.contains("0.23.2")), "陈旧描述必须同步版本");
        let commands = manifest["contributes"]["commands"].as_array().unwrap();
        let icon = |id: &str| commands.iter().find(|c| c["id"].as_str() == Some(id)).and_then(|c| c["icon"].as_str()).unwrap().to_owned();
        let run = icon("run");
        let compile = icon("compile");
        let auto = icon("auto-toggle");
        assert_eq!((run.as_str(), compile.as_str(), auto.as_str()), ("icons/run.svg", "icons/compile.svg", "icons/auto-toggle.svg"));
        let svgs = [include_str!("../icons/run.svg"), include_str!("../icons/compile.svg"), include_str!("../icons/auto-toggle.svg")];
        for (svg, fill) in svgs.iter().zip(["#15803D", "#1D4ED8", "#6D28D9"]) {
            assert!(svg.contains("viewBox=\"0 0 16 16\""), "{svg}");
            assert!(svg.contains(&format!("fill=\"{fill}\"")), "{svg}");
            assert!(svg.contains("fill=\"#FFFFFF\"") || svg.contains("stroke=\"#FFFFFF\""), "{svg}");
            assert!(svg.contains("rx=\"3.5\""), "{svg}");
            assert!(svg.matches("<svg").count() == 1 && svg.matches("</svg>").count() == 1, "{svg}");
        }
        // 三角、锤子、闪电形状不同，灰度/单色退化仍可区分。
        assert_ne!(svgs[0], svgs[1]);
        assert_ne!(svgs[1], svgs[2]);
        assert!(include_str!("../build.ps1").contains("'icons'"), "packaging must include icons/");
    }

    #[test]
    fn echo_startup_configs_include_javac_and_deps_for_exploded_cache() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "echo".into();
        c.launch = "java".into();
        let entries = configs("/project", &c, &["-javaagent:C:/Echo/echo-agent.jar=file:///x/project/.echo-agent/agent.properties".into()]).unwrap();
        let ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&"javac") && ids.contains(&"deps"), "echo 启动配置必须包含后台 javac 与 deps 任务: {ids:?}");
        assert!(!ids.contains(&"package"), "echo 不做 fat jar 打包: {ids:?}");
    }

    #[test]
    fn manifest_declares_hidden_state_variants_and_startup_context_activation() {
        let manifest: toml::Value = toml::from_str(include_str!("../plugin.toml")).unwrap();
        let activation: Vec<&str> = manifest["activation"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert!(activation.contains(&"on-startup-finished"), "启动即恢复顶部状态: {activation:?}");
        let commands = manifest["contributes"]["commands"].as_array().unwrap();
        for id in ["run", "compile", "auto-toggle"] {
            let c = commands.iter().find(|c| c["id"].as_str() == Some(id)).expect("原命令 ID 保留");
            assert!(c.get("when").is_none(), "原命令不能加 when，否则快捷键在非默认状态失效: {id}");
            assert!(!c.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false), "原命令仍可在命令面板执行: {id}");
        }
        let expected = [
            ("run-idle", "icons/run.svg"),
            ("run-preparing", "icons/run-preparing.svg"),
            ("run-running", "icons/run-running.svg"),
            ("compile-idle", "icons/compile.svg"),
            ("compile-compiling", "icons/compile-compiling.svg"),
            ("compile-ok", "icons/compile-ok.svg"),
            ("compile-failed", "icons/compile-failed.svg"),
            ("auto-toggle-on", "icons/auto-toggle.svg"),
            ("auto-toggle-off", "icons/auto-toggle-off.svg"),
            ("auto-toggle-unknown", "icons/auto-toggle-unknown.svg"),
        ];
        let toolbar: Vec<_> = manifest["contributes"]["menus"].as_array().unwrap().iter()
            .filter(|m| m["menu"].as_str() == Some("mainToolbar"))
            .collect();
        assert_eq!(toolbar.len(), expected.len());
        for (menu, (id, icon)) in toolbar.iter().zip(expected) {
            assert_eq!(menu["command"].as_str(), Some(id), "mainToolbar 顺序固定为 运行→编译→自动");
            let when = menu["when"].as_str().unwrap();
            assert!(when.contains("plugin.local.jrebel-integration."), "命名空间含带连字符的插件 ID: {when}");
            let cmd = commands.iter().find(|c| c["id"].as_str() == Some(id)).unwrap();
            assert_eq!(cmd["icon"].as_str(), Some(icon));
            assert_eq!(cmd["hidden"].as_bool(), Some(true), "状态变体不污染命令面板: {id}");
            assert!(!cmd["title"].as_str().unwrap().trim().is_empty());
        }
        let svgs = [
            ("icons/run.svg", include_str!("../icons/run.svg")),
            ("icons/run-preparing.svg", include_str!("../icons/run-preparing.svg")),
            ("icons/run-running.svg", include_str!("../icons/run-running.svg")),
            ("icons/compile.svg", include_str!("../icons/compile.svg")),
            ("icons/compile-compiling.svg", include_str!("../icons/compile-compiling.svg")),
            ("icons/compile-ok.svg", include_str!("../icons/compile-ok.svg")),
            ("icons/compile-failed.svg", include_str!("../icons/compile-failed.svg")),
            ("icons/auto-toggle.svg", include_str!("../icons/auto-toggle.svg")),
            ("icons/auto-toggle-off.svg", include_str!("../icons/auto-toggle-off.svg")),
            ("icons/auto-toggle-unknown.svg", include_str!("../icons/auto-toggle-unknown.svg")),
        ];
        for (name, svg) in svgs {
            assert!(svg.contains("viewBox=\"0 0 16 16\"") && svg.contains("width=\"16\" height=\"16\""), "{name}");
            assert!(svg.contains("rx=\"3.5\""), "{name}");
            assert!(svg.contains("fill=\"#FFFFFF\"") || svg.contains("stroke=\"#FFFFFF\""), "{name}");
            assert!(svg.matches("<svg").count() == 1 && svg.matches("</svg>").count() == 1, "{name}");
        }
        for (name, svg, fill) in [
            ("run-preparing", include_str!("../icons/run-preparing.svg"), "#B45309"),
            ("run-running", include_str!("../icons/run-running.svg"), "#15803D"),
            ("compile-compiling", include_str!("../icons/compile-compiling.svg"), "#B45309"),
            ("compile-ok", include_str!("../icons/compile-ok.svg"), "#15803D"),
            ("compile-failed", include_str!("../icons/compile-failed.svg"), "#B91C1C"),
            ("auto-toggle-off", include_str!("../icons/auto-toggle-off.svg"), "#6B7280"),
            ("auto-toggle-unknown", include_str!("../icons/auto-toggle-unknown.svg"), "#64748B"),
        ] {
            assert!(svg.contains(&format!("fill=\"{fill}\"")), "{name} color {fill}");
        }
    }

    fn context_is(mock: &MockHost, key: &str, expected: ContextValue) {
        assert_eq!(mock.context_keys().get(key), Some(&expected), "context {key}");
    }

    #[test]
    fn toolbar_context_tracks_run_compile_auto_states_and_variant_clicks() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read",
            "ide.commands", "process:java", "process:mvn",
        ]);
        mock.add_project("/project");
        mock.set_setting("agentLibrary", "\"C:/JRebel/jrebel.jar\"");
        let mut c = config();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![
            openidea_plugin::PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
            openidea_plugin::PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() },
        ]);
        mock.on_command("file.save", |_| Ok(None));
        let invocation = mock.invocation();
        let text = |s: &str| ContextValue::Text(s.into());

        auto::refresh_status("/project").unwrap();
        context_is(&mock, "run-state", text("idle"));
        context_is(&mock, "compile-state", text("idle"));
        context_is(&mock, "auto-enabled", ContextValue::Flag(true));

        // 自动编译变体点击复用 auto-toggle handler。
        let off = Integration.run_command("auto-toggle-on", &invocation, None).unwrap().unwrap();
        assert!(off.contains("自动关"), "{off}");
        context_is(&mock, "auto-enabled", ContextValue::Flag(false));
        assert!(mock.status_items()["auto"].text.contains("自动关"));
        let on = Integration.run_command("auto-toggle-off", &invocation, None).unwrap().unwrap();
        assert!(on.contains("自动开"), "{on}");
        context_is(&mock, "auto-enabled", ContextValue::Flag(true));

        // 运行变体点击复用 run handler；准备→运行→空闲连续更新 context。
        let running = Integration.run_command("run-preparing", &invocation, None).unwrap().unwrap();
        assert!(running.contains("已请求运行服务"), "{running}");
        context_is(&mock, "run-state", text("preparing"));
        assert_eq!(mock.configuration_runs().len(), 1);
        let started = openidea_plugin::Event::Other {
            kind: "run-started".into(),
            data: r#"{"id":"mock-run-0","config":"app","debug":false}"#.into(),
        };
        <Integration as Plugin>::handle_events(&mut Integration, &[started], &invocation);
        context_is(&mock, "run-state", text("running"));
        let exited = openidea_plugin::Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"mock-run-0","config":"app","status":0,"killed":true}"#.into(),
        };
        <Integration as Plugin>::handle_events(&mut Integration, &[exited], &invocation);
        context_is(&mock, "run-state", text("idle"));

        // 编译变体点击复用 compile handler；失败→重试成功。
        let first = Integration.run_command("compile-failed", &invocation, None).unwrap().unwrap();
        assert!(first.contains("已受理") || first.contains("正在编译"), "{first}");
        context_is(&mock, "compile-state", text("compiling"));
        let failed = openidea_plugin::Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"mock-run-1","config":"compile","status":1,"killed":false}"#.into(),
        };
        <Integration as Plugin>::handle_events(&mut Integration, &[failed], &invocation);
        context_is(&mock, "compile-state", text("failed"));
        let retry = Integration.run_command("compile-ok", &invocation, None).unwrap().unwrap();
        assert!(retry.contains("已受理") || retry.contains("正在编译"), "{retry}");
        context_is(&mock, "compile-state", text("compiling"));
        let ok = openidea_plugin::Event::Other {
            kind: "run-exited".into(),
            data: r#"{"id":"mock-run-2","config":"compile","status":0,"killed":false}"#.into(),
        };
        <Integration as Plugin>::handle_events(&mut Integration, &[ok], &invocation);
        context_is(&mock, "compile-state", text("ok"));

        // 重置后状态栏与 context 同步回到默认值。
        auto::reset("/project").unwrap();
        context_is(&mock, "run-state", text("idle"));
        context_is(&mock, "compile-state", text("idle"));
        context_is(&mock, "auto-enabled", ContextValue::Flag(true));
        assert!(mock.status_items()["auto"].text.contains("自动开"));
    }

    pub(crate) fn config() -> Config {
        Config { engine: "jrebel".into(), enabled: true, launch: "maven-boot".into(), pom: "app/pom.xml".into(), profile: String::new(), profile_mode: Some("manual".into()), java_args: vec!["-jar".into(), "app.jar".into()], jvm_args: vec![], app_args: vec![], build_tool: "mvn".into(), compile_args: vec!["-DskipTests".into(), "compile".into()], modules: vec![Module { path: "app".into(), enabled: true, classes: vec!["target/classes".into()], resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into() }] }
    }

    fn set_debug_run_configurations(mock: &MockHost, configs: Vec<openidea_plugin::PluginRunConfiguration>) {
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
            openidea_plugin::PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
    }

    #[test]
    fn maven_compile_and_package_run_serially() {
        // 默认串行 reactor，不再带 -T 1C 等并行标志。
        let _mock = MockHost::install();
        let c = config();
        assert!(c.compile_args.iter().all(|a| a != "-T" && a != "1C" && a != "--threads" && !a.starts_with("-T") && !a.starts_with("--threads")));
        let entries = configs("/p", &c, &["/p/agent.dll".to_string()]).unwrap();
        let compile = entries.into_iter().find(|e| e.id == "compile").unwrap();
        assert!(compile.args.iter().all(|a| a != "-T" && a != "1C" && !a.starts_with("--threads")), "{:?}", compile.args);
        assert!(compile.args.contains(&"compile".to_string()));
    }

    #[test]
    fn repair_clean_config_is_module_scoped_without_am_or_global_clean() {
        let _mock = MockHost::install();
        let mut c = config();
        c.compile_args = vec![
            "-T".into(), "1C".into(), "-pl".into(), "app".into(), "-am".into(), "clean".into(),
            "-Pdev".into(), "-DskipTests".into(), "compile".into(),
        ];
        let repair_args = repair_maven_args(&c.compile_args);
        assert_eq!(repair_args, vec!["-Pdev", "-DskipTests", "compile"]);
        assert!(repair_args.iter().all(|a| a != "clean"), "普通修复基础配置也不能含 clean");
        let clean_args = repair_clean_maven_args(&c.compile_args);
        assert_eq!(clean_args, vec!["-Pdev", "-DskipTests"]);
        assert!(clean_args.iter().all(|a| a != "-T" && a != "-pl" && a != "-am" && !a.starts_with("--threads")
            && a != "clean" && a != "compile" && a != "package" && a != "install" && a != "deploy"));
        assert_eq!(
            auto::repair_clean_extra_args(&["app".into(), "lib".into()]).unwrap(),
            vec!["-pl", "app,lib", "clean"]
        );
        for bad in [
            vec![],
            vec!["".into()],
            vec![".".into()],
            vec!["/".into()],
            vec!["../outside".into()],
            vec!["!app".into()],
            vec!["app/*".into()],
            vec!["app,lib".into()],
            vec!["-am".into()],
        ] {
            assert!(auto::repair_clean_extra_args(&bad).is_err(), "必须拒绝不可靠清理范围：{bad:?}");
        }
        assert_eq!(auto::repair_extra_args(&["app".into()]), vec!["-pl", "app", "-am"]);
        let entries = configs("/p", &c, &["/p/agent.dll".to_string()]).unwrap();
        let clean = entries.iter().find(|e| e.id == "repair-clean").expect("repair-clean config");
        assert_eq!(clean.args, vec!["-Pdev", "-DskipTests"]);
        assert!(
            clean.args.iter().all(|a| a != "clean" && a != "compile" && a != "package" && a != "-am" && a != "-pl"),
            "宿主直接运行 repair-clean 基础配置绝不能触发全局 clean：{:?}",
            clean.args
        );
    }

    #[test]
    fn debug_engine_launches_fat_jar_directly_and_offers_package() {
        // yudao 364 个依赖展开进 spring-boot:run 的 java 命令行会超 Windows 32767 上限(error=206)，
        // debug 引擎必须改走 java -jar <fat jar>，JDWP 才能直接挂上。
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.add_project("/project");
        mock.add_file("yudao-server/target/yudao-server.jar", "jar");
        let mut c = config();
        c.engine = "debug".into();
        c.pom = "yudao-server/pom.xml".into();
        c.launch = "maven-boot".into();
        c.profile = "local1".into();
        let flags = vec!["-javaagent:C:/Echo/echo-agent.jar=file:///D:/workspace/AITravel/Back/.echo-agent/agent.properties".to_string()];
        let entries = configs("/project", &c, &flags).unwrap();
        let app = &entries[0];
        assert_eq!(app.program, "java");
        assert!(app.args.iter().all(|a| !a.contains("spring-boot:run")), "{:?}", app.args);
        let i = app.args.iter().position(|a| a == "-jar").expect("direct java -jar launch");
        assert_eq!(app.args[i + 1], "yudao-server/target/yudao-server.jar");
        assert!(app.args.iter().any(|a| a.contains("spring.profiles.active=local1")));
        let pkg = entries.iter().find(|e| e.id == "package").expect("debug package helper");
        assert_eq!(pkg.args.last().map(String::as_str), Some("package"));
        assert_eq!(pkg.args, vec!["-DskipTests", "-Dmaven.test.skip=true", "package"]);
        assert!(pkg.args.iter().all(|a| !a.starts_with("-T") && !a.starts_with("--threads")));
    }

    #[test]
    fn package_args_are_serial_skip_test_compile_and_preserve_explicit_intent() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // 默认 -DskipTests：补 maven.test.skip 跳过测试源码编译，保留模块/profile 参数并移除并行标志。
        assert_eq!(
            package_maven_args(&args(&["-T", "1C", "-pl", "ruoyi-admin", "-am", "-Pdev", "-DskipTests", "compile"])),
            args(&["-pl", "ruoyi-admin", "-am", "-Pdev", "-DskipTests", "-Dmaven.test.skip=true", "package"]),
        );
        assert_eq!(
            package_maven_args(&args(&["--threads", "4", "-T2", "-pl", "app", "-am", "-DskipTests=true", "compile"])),
            args(&["-pl", "app", "-am", "-DskipTests=true", "-Dmaven.test.skip=true", "package"]),
        );
        // 未显式设置 maven.test.skip 且没有跑测试意图才补；已有设置或明确测试意图原样保留。
        assert_eq!(
            package_maven_args(&args(&["-DskipTests", "-Dmaven.test.skip=true", "compile"])),
            args(&["-DskipTests", "-Dmaven.test.skip=true", "package"]),
        );
        assert_eq!(
            package_maven_args(&args(&["-DskipTests", "-Dmaven.test.skip=false", "compile"])),
            args(&["-DskipTests", "-Dmaven.test.skip=false", "package"]),
        );
        assert_eq!(
            package_maven_args(&args(&["-DskipTests=false", "compile"])),
            args(&["-DskipTests=false", "package"]),
        );
        assert_eq!(
            package_maven_args(&args(&["-DskipTests", "-Dtest=InspectionLookupQueryTest", "compile"])),
            args(&["-DskipTests", "-Dtest=InspectionLookupQueryTest", "package"]),
        );
        assert_eq!(
            package_maven_args(&args(&["-Pdev", "compile"])),
            args(&["-Pdev", "package"]),
        );
        // 没有 compile 目标时必须追加 package，不能覆盖末尾参数。
        assert_eq!(
            package_maven_args(&args(&["-Pdev", "-DskipTests"])),
            args(&["-Pdev", "-DskipTests", "-Dmaven.test.skip=true", "package"]),
        );
        assert_eq!(
            package_maven_args(&args(&["-Pdev"])),
            args(&["-Pdev", "package"]),
        );
    }

    #[test]
    fn first_missing_jar_launch_path_matches_package_target() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.add_project("/project");
        mock.add_file("ruoyi-admin/pom.xml", "<project><parent><artifactId>oaV2-server</artifactId></parent><artifactId>oaV2-server-admin</artifactId></project>");
        let mut c = config();
        c.engine = "debug".into();
        c.pom = "ruoyi-admin/pom.xml".into();
        c.compile_args = vec!["-T".into(), "1C".into(), "-pl".into(), "ruoyi-admin".into(), "-am".into(), "-Pdev".into(), "-DskipTests".into(), "compile".into()];
        let agent = vec!["-javaagent:C:/Echo/echo-agent.jar".to_owned()];
        let expected_pkg = vec![
            "-pl", "ruoyi-admin", "-am", "-Pdev", "-DskipTests", "-Dmaven.test.skip=true", "package",
        ];

        // maven-boot 首次无 jar：启动路径按 POM 推导为 package 的目标 jar，不再落到 spring-boot:run。
        c.launch = "maven-boot".into();
        let entries = configs("/project", &c, &agent).unwrap();
        let app = &entries[0];
        assert_eq!(app.program, "java");
        let i = app.args.iter().position(|a| a == "-jar").expect("首次无 jar 也使用 java -jar");
        assert_eq!(app.args[i + 1], "ruoyi-admin/target/oaV2-server-admin.jar");
        assert_eq!(entries.iter().find(|e| e.id == "package").unwrap().args, expected_pkg);

        // launch=java 时规范化项目内路径，启动 -jar 与打包后校验目标完全一致。
        c.launch = "java".into();
        c.java_args = vec!["-jar".into(), "./ruoyi-admin/target/oaV2-server-admin.jar".into()];
        let entries = configs("/project", &c, &agent).unwrap();
        let app = &entries[0];
        let i = app.args.iter().position(|a| a == "-jar").unwrap();
        assert_eq!(app.args[i + 1], "ruoyi-admin/target/oaV2-server-admin.jar");
        let p = host::project_of("/project").unwrap();
        assert!(!super::auto::managed_java_jar(&p, "/project", &c).map(|rel| p.exists(&rel).unwrap_or(false)).unwrap_or(false));

        // 打包产出目标后，同一配置的启动路径保持一致且通过存在性校验。
        mock.add_file("ruoyi-admin/target/oaV2-server-admin.jar", "jar");
        let entries = configs("/project", &c, &agent).unwrap();
        let app = &entries[0];
        let i = app.args.iter().position(|a| a == "-jar").unwrap();
        assert_eq!(app.args[i + 1], "ruoyi-admin/target/oaV2-server-admin.jar");
        let rel = super::auto::managed_java_jar(&p, "/project", &c).unwrap();
        assert_eq!(rel, "ruoyi-admin/target/oaV2-server-admin.jar");
        assert!(p.exists(&rel).unwrap());
    }

    #[test]
    fn fat_jar_is_found_via_exists_even_when_target_is_ignored() {
        // 真实宿主 find_files 会跳过 .gitignore 里的 target/；这里用 exists 探测 pom 推导的 jar 名。
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.add_project("/project");
        mock.add_file(
            "yudao-server/pom.xml",
            "<project><parent><groupId>cn.iocoder.boot</groupId><artifactId>yudao</artifactId><version>2.4.1-SNAPSHOT</version></parent><artifactId>yudao-server</artifactId><dependencies><dependency><artifactId>ignored-dep</artifactId></dependency></dependencies></project>",
        );
        // 只按 pom 推导名存在；若仍用 find_files 的目录通配或误取 parent/依赖 artifactId 都会失败。
        mock.add_file("yudao-server/target/yudao-server.jar", "jar");
        assert_eq!(fat_jar_names(&"<project><parent><artifactId>yudao</artifactId></parent><artifactId>yudao-server</artifactId></project>", "yudao-server"), vec!["yudao-server.jar"]);
        assert_eq!(fat_jar_names(&"<project><artifactId>demo</artifactId><version>1.2.3</version></project>", "demo"), vec!["demo-1.2.3.jar", "demo.jar"]);
        assert_eq!(fat_jar_names(&"<project><artifactId>demo</artifactId><version>1.2.3</version><build><finalName>custom-app</finalName></build></project>", "demo"), vec!["custom-app.jar", "demo-1.2.3.jar", "demo.jar"]);
        let p = host::project_of("/project").unwrap();
        assert_eq!(find_fat_jar(&p, "yudao-server", "/project").as_deref(), Some("yudao-server/target/yudao-server.jar"));
    }

    #[test]
    fn spring_profile_is_read_from_application_yaml() {
        assert_eq!(active_profile("spring:\n  application:\n    name: x\n  profiles:\n    active: local1\n"), Some("local1".into()));
        assert_eq!(active_profile("  profiles:\n    active: \"pro\"   # 生产\n"), Some("pro".into()));
        assert_eq!(active_profile("  profiles:\n    active: [a, b]\n"), Some("a".into()));
        assert_eq!(active_profile("  profiles:\n    active: ${SPRING_PROFILES_ACTIVE:local1}\n"), Some("local1".into()));
        assert_eq!(active_profile("spring.profiles.active: dev\n"), Some("dev".into()));
        // 没有 profiles 段时不能把别处的 active 当成 profile
        assert_eq!(active_profile("server:\n  active: true\n"), None);
        assert_eq!(first_profile(" "), None);
        // Maven 资源占位符不是已经解析好的 profile；无默认值的环境变量也不能把变量名当值。
        assert_eq!(active_profile("spring:\n  profiles:\n    active: @profiles.active@\n"), None);
        assert_eq!(first_profile("@profiles.active@"), None);
        assert_eq!(first_profile("${SPRING_PROFILES_ACTIVE}"), None);
        assert_eq!(first_profile("${SPRING_PROFILES_ACTIVE:local1}"), Some("local1".into()));
    }

    #[test]
    fn maven_default_profile_is_resolved_from_parent_pom() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.add_project("/project");
        let parent = r#"<project><profiles>
            <!-- <profile><id>ghost</id><properties><profiles.active>ghost</profiles.active></properties><activation><activeByDefault>true</activeByDefault></activation></profile> -->
            <profile><id>local</id><properties><profiles.active>local</profiles.active></properties></profile>
            <profile><id>dev</id><properties><profiles.active>dev</profiles.active></properties><activation><activeByDefault>true</activeByDefault></activation></profile>
        </profiles></project>"#;
        mock.add_file("pom.xml", parent);
        mock.add_file("ruoyi-admin/pom.xml", "<project><parent><artifactId>oaV2-server</artifactId></parent><artifactId>oaV2-server-admin</artifactId></project>");
        assert_eq!(default_profile_in_pom(parent).as_deref(), Some("dev"));
        let p = host::project_of("/project").unwrap();
        assert_eq!(default_maven_profile(&p, "ruoyi-admin/pom.xml").as_deref(), Some("dev"));
        assert_eq!(default_maven_profile(&p, "pom.xml").as_deref(), Some("dev"));
        assert_eq!(default_maven_profile(&p, "missing/pom.xml"), None);
    }

    #[test]
    fn stale_profile_placeholder_is_repaired_and_never_reaches_launch_arguments() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", r#"<project><profiles><profile><id>dev</id><properties><profiles.active>dev</profiles.active></properties><activation><activeByDefault>true</activeByDefault></activation></profile></profiles></project>"#);
        mock.add_file("ruoyi-admin/pom.xml", "<project><parent><artifactId>oaV2-server</artifactId></parent><artifactId>oaV2-server-admin</artifactId></project>");
        mock.add_file("ruoyi-admin/target/oaV2-server-admin.jar", "jar");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "ruoyi-admin/pom.xml".into();
        c.profile = "@profiles.active@".into();
        c.java_args = vec!["-jar".into(), "ruoyi-admin/target/oaV2-server-admin.jar".into()];
        c.jvm_args.clear();
        save("/project", &c).unwrap();

        let loaded = load("/project").unwrap().unwrap();
        assert_eq!(loaded.profile, "dev");
        let stored: Config = serde_json::from_str(&host::storage::get(&project_key("/project")).unwrap().unwrap()).unwrap();
        assert_eq!(stored.profile, "dev", "修复后的配置必须落盘，不能每次只修内存");
        let agent = vec!["-javaagent:C:/Echo/echo-agent.jar".to_owned()];
        // 模拟宿主仍持有旧 Config：即使绕过 load，configs 也不能输出 Maven 占位符。
        let entries = configs("/project", &c, &agent).unwrap();
        assert_eq!(entries[0].program, "java");
        assert!(entries[0].args.contains(&"-Dspring.profiles.active=dev".to_owned()), "{:?}", entries[0].args);
        assert!(entries[0].args.iter().all(|a| !a.contains("@profiles") && !a.contains("${")), "{:?}", entries[0].args);

        let mut no_default = c.clone();
        no_default.profile = "${SPRING_PROFILES_ACTIVE}".into();
        no_default.pom = "missing/pom.xml".into();
        let entries = configs("/project", &no_default, &agent).unwrap();
        assert!(entries[0].args.iter().all(|a| !a.contains("SPRING_PROFILES_ACTIVE") && !a.contains("@")), "{:?}", entries[0].args);
    }

    #[test]
    fn paths_and_xml_are_safe() {
        for p in ["../secret", "a/../../b", "C:/outside", "/outside", "a\\..\\b", "a\n"] { assert!(relative(p).is_err(), "{p}"); }
        assert_eq!(relative("./a\\b").unwrap(), "a/b");
        let text = rebel("C:/Work & Test/\"X\"", &config().modules[0]).unwrap();
        assert!(text.contains("C:/Work &amp; Test/&quot;X&quot;/app/target/classes"));
        assert!(text.contains("http://www.zeroturnaround.com"));
    }

    #[test]
    fn native_agent_and_forked_maven_jvm_have_correct_quoting() {
        // launch=java 分支现在会读 javaPath 设置，未装 MockHost 时 host 调用会 panic。
        // 必须绑定变量：MockHost 是 RAII guard，立即 drop 会把 mock 卸载掉。
        let _mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        assert!(agent_arg("relative/jrebel.jar").is_err());
        assert!(agent_arg("C:/x\"/jrebel64.dll").is_err());
        // JRebel 本体是 jar，必须走 -javaagent；native 库才走 -agentpath。
        assert_eq!(agent_arg("C:\\Program Files\\JRebel\\lib\\jrebel.jar").unwrap(), "-javaagent:C:/Program Files/JRebel/lib/jrebel.jar");
        let agent = agent_arg("C:\\Program Files\\JRebel\\lib\\jrebel64.dll").unwrap();
        let flags = [agent.clone()];
        let list = configs("C:/My Project", &config(), &flags).unwrap();
        assert_eq!(list[0].program, "mvn");
        assert_eq!(list[0].args[3], "-Dspring-boot.run.jvmArguments=\"-agentpath:C:/Program Files/JRebel/lib/jrebel64.dll\"");
        assert!(!list[1].args.iter().any(|s| s.contains("agentpath")));
        let mut c = config(); c.launch = "java".into();
        // 未设置 javaPath 时回落到 PATH 上的 java。
        assert_eq!(configs("/p", &c, &flags).unwrap()[0].program, "java");
        assert_eq!(configs("/p", &c, &flags).unwrap()[0].args, vec![agent, "-jar".into(), "app.jar".into()]);
    }

    #[test]
    fn mappings_keep_backups_and_are_idempotent() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        let p = mock.invocation().project().unwrap();
        let path = "app/src/main/resources/rebel.xml";
        mock.add_file(path, "original");
        mock.add_file(&format!("{path}.jrebel-backup"), "older");
        generate(&p, &config()).unwrap();
        // 单个固定备份位，覆盖写：不会随每次改动无限增殖。
        assert_eq!(p.read_file(&format!("{path}.jrebel-backup")).unwrap(), "original");
        generate(&p, &config()).unwrap();
        assert!(!p.exists(&format!("{path}.jrebel-backup-1")).unwrap());
    }

    #[test]
    fn project_settings_are_isolated_and_disable_removes_launch() {
        let mock = MockHost::install();
        mock.set_setting("agentLibrary", "\"C:/JRebel/lib/jrebel64.dll\"");
        save("/one", &config()).unwrap();
        assert!(load("/two").unwrap().is_none());
        assert_eq!(Integration.configurations("/one").len(), 6);
        let mut c = config(); c.enabled = false; save("/one", &c).unwrap();
        assert_eq!(Integration.configurations("/one").len(), 1);
        save("D:/workspace/Back", &config()).unwrap();
        assert!(load("D:\\workspace\\Back").unwrap().is_some());
        assert!(load("\\\\?\\D:\\workspace\\Back").unwrap().is_some());
        assert_eq!(Integration.configurations("D:\\workspace\\Back").len(), 6);
    }

    #[test]
    fn invalid_config_does_not_write_files() {
        let mock = MockHost::install();
        let p = mock.invocation().project().unwrap();
        let mut c = config(); c.modules[0].classes = vec!["../outside".into()];
        assert!(generate(&p, &c).is_err());
        assert!(!p.exists("app/src/main/resources/rebel.xml").unwrap());
        c = config(); c.jvm_args = vec!["-agentpath:duplicate".into()]; assert!(validate(&c).is_err());
        c = config(); c.jvm_args = vec!["-Dx=\"bad\"".into()]; assert!(configs("/p", &c, &["-agentpath:/x.so".to_string()]).is_err());
    }

    #[test]
    fn denied_write_keeps_original_and_does_not_enable_project() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.set_setting("agentLibrary", "\"C:/JRebel/lib/jrebel64.dll\"");
        let mut old = config(); old.enabled = false; save("/project", &old).unwrap();
        mock.add_file("app/src/main/resources/rebel.xml", "user mapping");
        let edited = serde_json::to_string(&config()).unwrap();
        mock.answer_next_prompt(Some(&[&edited]));
        assert!(matches!(Integration.run_command("configure", &mock.invocation(), None), Err(Error::Denied(_))));
        assert!(!load("/project").unwrap().unwrap().enabled);
        assert_eq!(mock.invocation().project().unwrap().read_file("app/src/main/resources/rebel.xml").unwrap(), "user mapping");
    }

    #[test]
    fn engine_selection_prefers_configured_engine_and_falls_back_when_unavailable() {
        let mock = MockHost::install();
        // 什么都没配：内嵌 Agent 按版本释放后 echo 可用，不再要求手填旧 jar。
        assert_eq!(new_engine().unwrap(), "echo");
        // 旧界面缓存的默认值 "echo" 直接可用。
        mock.set_setting("engine", "\"echo\"");
        assert_eq!(new_engine().unwrap(), "echo");
        // 显式选择 hotswap 且配置了 JBR 时优先 hotswap。
        mock.set_setting("engine", "\"hotswap\"");
        mock.set_setting("hotswapJbr", "\"C:/jbr-17/bin/java.exe\"");
        assert_eq!(new_engine().unwrap(), "hotswap");
        // 手选 echoAgentJar 且选了 echo：echo 优先。
        mock.set_setting("echoAgentJar", "\"C:/Echo/echo-agent.jar\"");
        mock.set_setting("engine", "\"echo\"");
        assert_eq!(new_engine().unwrap(), "echo");
        // 引擎留空（新版设置界面）：echo（内嵌 Agent）优先，其次 debug。
        mock.set_setting("engine", "\"\"");
        assert_eq!(new_engine().unwrap(), "echo");
        // 显式选择 jrebel 且配置了 agentLibrary：使用可选旧引擎。
        mock.set_setting("agentLibrary", "\"C:/JRebel/jrebel.jar\"");
        mock.set_setting("engine", "\"jrebel\"");
        assert_eq!(new_engine().unwrap(), "jrebel");
        mock.set_setting("engine", "\"java\"");
        assert!(new_engine().unwrap_err().to_string().contains("无效"));
    }

    #[test]
    fn ui_feedback_survives_rerender_and_is_escaped() {
        let _mock = MockHost::install().with_capabilities(&["storage"]);
        assert_eq!(ui_message_banner("/p"), "");
        set_ui_message("/p", "error", "设置失败 <hotswapJbr> & 重试");
        let banner = ui_message_banner("/p");
        assert!(banner.contains("notice error"), "{banner}");
        assert!(banner.contains("设置失败 &lt;hotswapJbr&gt; &amp; 重试"), "{banner}");
        set_ui_message("/p", "info", "已保存");
        assert!(ui_message_banner("/p").contains("class=\"notice\""));
        clear_ui_message("/p");
        assert_eq!(ui_message_banner("/p"), "");
    }

    #[test]
    fn console_controls_render_above_the_module_list() {
        // 主操作和环境必须在模块列表之前；低频配置收进折叠的高级配置区。
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.add_project("/project");
        save("/project", &config()).unwrap();
        let mut plugin = Integration;
        let view = plugin.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        let actions = html.find("<div class=\"actions\">").expect("actions block");
        let section = html.find("<section class=\"section\">").expect("module section");
        let list = html.find("<ul id=\"module-list\">").expect("module list");
        let advanced = html.find("<details class=\"advanced\"").expect("advanced details");
        assert!(actions < section && section < list && section < advanced, "primary controls before module list, advanced after");
        assert!(html.contains("<summary>高级配置</summary>"));
        for action in ["run", "compile", "auto-toggle", "profile-select"] {
            let marker = format!("data-action=\"{action}\"");
            let pos = html.find(&marker).unwrap_or_else(|| panic!("missing {action}"));
            assert!(pos < section, "{action} must be above the module list");
        }
        for action in ["setup", "configure", "engine-select", "reload-status", "open-settings", "reset"] {
            let marker = format!("data-action=\"{action}\"");
            let pos = html.find(&marker).unwrap_or_else(|| panic!("missing {action}"));
            assert!(pos > advanced, "{action} must be inside the collapsed advanced section");
        }
        assert!(html.contains("<h1>Echo Hot Reload</h1>"));
        assert!(!html.contains("Echo JRebel"));
    }

    #[test]
    fn console_renders_search_batch_history_and_failure_status() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        let mut second = c.modules[0].clone();
        second.path = "lib2".into();
        second.enabled = false;
        c.modules.push(second);
        save("/project", &c).unwrap();
        let event = openidea_plugin::Event::Other { kind: "java-classes-redefined".into(), data: r#"{"session":"dbg-x","config":"app","classes":["com.a.Foo"],"error":"obsolete method"}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[event], &mock.invocation());
        let view = Integration.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("最近类重定义失败"));
        assert!(html.contains("class=\"reload fail\""));
        assert!(html.contains("最近重载记录（1）"));
        assert!(html.contains("id=\"module-search\""));
        assert!(html.contains("data-batch=\"on\"") && html.contains("data-batch=\"off\""));
        assert!(html.contains("data-select=\"lib2\""));
        assert!(html.contains("position:sticky"));
        assert!(html.contains("status-dot"));
    }

    #[test]
    fn refresh_spring_command_targets_current_single_agent_and_reports_no_agent() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let err = Integration.run_command("refresh-spring", &mock.invocation(), None).unwrap_err().to_string();
        assert!(err.contains("无 Agent"), "{err}");
        let status = serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "agent-uuid-7", "state": "ready",
            "updated_at": 1u64, "message": "ready", "request_target": "", "request_seq": 0
        });
        let p = mock.invocation().project().unwrap();
        p.write_file(".echo-agent/status.json", &status.to_string()).unwrap();
        let message = Integration.run_command("refresh-spring", &mock.invocation(), None).unwrap().unwrap();
        assert!(message.contains("等待回执") && message.contains("agent-uuid-7"), "{message}");
        let request: serde_json::Value = serde_json::from_str(&p.read_file(".echo-agent/refresh-request.json").unwrap()).unwrap();
        assert_eq!(request["target"], "agent-uuid-7");
        assert_eq!(request["kind"], "manual");
        assert!(request["seq"].as_u64().unwrap() > 0);
    }

    #[test]
    fn batch_toggle_updates_selected_modules_and_keeps_one_enabled() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        let mut second = c.modules[0].clone();
        second.path = "lib2".into();
        second.enabled = false;
        c.modules.push(second);
        save("/project", &c).unwrap();
        let invocation = mock.invocation();
        assert!(batch_toggle(&invocation, &["app".into(), "lib2".into()], false).is_err());
        assert!(load("/project").unwrap().unwrap().modules[0].enabled, "全部停用被拒后不能落盘");
        assert_eq!(batch_toggle(&invocation, &["lib2".into()], true).unwrap(), 1);
        assert!(load("/project").unwrap().unwrap().modules.iter().all(|m| m.enabled));
        assert_eq!(batch_toggle(&invocation, &["lib2".into()], true).unwrap(), 0);
    }

    #[test]
    fn edited_config_repairs_profile_and_tells_user_to_reload_host_config() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", r#"<project><profiles><profile><id>dev</id><properties><profiles.active>dev</profiles.active></properties><activation><activeByDefault>true</activeByDefault></activation></profile></profiles></project>"#);
        mock.add_file("ruoyi-admin/pom.xml", "<project><parent><artifactId>oaV2-server</artifactId></parent><artifactId>oaV2-server-admin</artifactId></project>");
        mock.set_setting("echoAgentJar", "\"C:/Echo/echo-agent.jar\"");
        let mut old = config();
        old.engine = "debug".into();
        old.launch = "java".into();
        old.pom = "ruoyi-admin/pom.xml".into();
        old.profile = "dev".into();
        old.java_args = vec!["-jar".into(), "ruoyi-admin/target/oaV2-server-admin.jar".into()];
        old.jvm_args.clear();
        save("/project", &old).unwrap();
        let mut edited = old.clone();
        edited.profile = "@profiles.active@".into();
        let edited = serde_json::to_string(&edited).unwrap();
        mock.answer_next_prompt(Some(&[&edited]));
        let message = Integration.run_command("configure", &mock.invocation(), None).unwrap().unwrap();
        assert!(message.contains("完全重载 Echo Hot Reload 插件") && message.contains("重启 OpenIDEA"), "{message}");
        let stored = load("/project").unwrap().unwrap();
        assert_eq!(stored.profile, "dev");
        assert_eq!(stored.engine, "debug");
    }

    #[test]
    fn migration_repairs_old_profile_and_explains_host_reload_requirement() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", r#"<project><profiles><profile><id>dev</id><properties><profiles.active>dev</profiles.active></properties><activation><activeByDefault>true</activeByDefault></activation></profile></profiles></project>"#);
        mock.add_file("ruoyi-admin/pom.xml", "<project><parent><artifactId>oaV2-server</artifactId></parent><artifactId>oaV2-server-admin</artifactId></project>");
        mock.set_setting("echoAgentJar", "\"C:/Echo/echo-agent.jar\"");
        let mut old = config();
        old.engine = "jrebel".into();
        old.launch = "java".into();
        old.pom = "ruoyi-admin/pom.xml".into();
        old.profile = "@profiles.active@".into();
        old.java_args = vec!["-jar".into(), "ruoyi-admin/target/oaV2-server-admin.jar".into()];
        old.jvm_args.clear();
        save("/project", &old).unwrap();
        mock.answer_next_prompt(Some(&["debug"]));
        let message = Integration.run_command("engine-select", &mock.invocation(), None).unwrap().unwrap();
        assert!(message.contains("完全重载 Echo Hot Reload 插件") && message.contains("重启 OpenIDEA"), "{message}");
        let stored = load("/project").unwrap().unwrap();
        assert_eq!(stored.engine, "debug");
        assert_eq!(stored.profile, "dev");
    }

    const MAVEN_PANEL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<project version="4">
  <component name="MavenImportPreferences">
    <option name="generalSettings"><MavenGeneralSettings /></option>
    <option name="explicitlyEnabledProfiles" value="local" />
    <option name="explicitlyDisabledProfiles" value="prod,dev,supplierProd" />
  </component>
</project>"#;

    fn profile_project(mock: &MockHost) {
        mock.add_project("/project");
        mock.add_file("pom.xml", r#"<project><profiles>
            <profile><id>local</id><properties><profiles.active>local</profiles.active></properties></profile>
            <profile><id>prod</id><properties><profiles.active>prod</profiles.active></properties></profile>
            <profile><id>dev</id><properties><profiles.active>dev</profiles.active></properties><activation><activeByDefault>true</activeByDefault></activation></profile>
        </profiles></project>"#);
        mock.add_file(".idea/workspace.xml", MAVEN_PANEL);
    }

    #[test]
    fn maven_panel_profiles_are_parsed_from_workspace_xml() {
        assert_eq!(parse_workspace_profiles(MAVEN_PANEL), Some(IdeaProfiles { enabled: vec!["local".into()], disabled: vec!["prod".into(), "dev".into(), "supplierProd".into()] }));
        // 注释里的旧选择不算；没有显式选项时返回 None，继续回退 POM。
        assert!(parse_workspace_profiles("<project><component name=\"MavenImportPreferences\"><!-- <option name=\"explicitlyEnabledProfiles\" value=\"dev\" /> --></component></project>").is_none());
        assert!(parse_workspace_profiles("<project />").is_none());
        assert_eq!(manual_profile(" local ").unwrap(), "local");
        assert!(manual_profile("local,test").is_err());
        assert!(manual_profile("local\n-Dx=y").is_err());
    }

    #[test]
    fn spring_profile_auto_follows_maven_panel_instead_of_pom_default() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        profile_project(&mock);
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "pom.xml".into();
        c.profile_mode = auto_profile_mode();
        c.profile = "dev".into();
        save("/project", &c).unwrap();

        let loaded = load("/project").unwrap().unwrap();
        assert_eq!(loaded.profile_mode.as_deref(), Some("auto"));
        assert_eq!(loaded.profile, "local", "显式勾选的 local 必须覆盖 POM 的 activeByDefault=dev");
        let info = effective_profile("/project", &loaded);
        assert_eq!((info.value.as_str(), info.source), ("local", ProfileSource::MavenPanel));
        let entries = configs("/project", &loaded, &["-javaagent:C:/Echo/echo-agent.jar".into()]).unwrap();
        assert!(entries[0].args.contains(&"-Dspring.profiles.active=local".into()), "{:?}", entries[0].args);
        assert!(!entries[0].args.iter().any(|a| a.contains("profiles.active=dev")), "{:?}", entries[0].args);
    }

    #[test]
    fn profile_falls_back_to_pom_and_manual_or_jvm_args_win() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", r#"<project><profiles><profile><id>dev</id><properties><profiles.active>dev</profiles.active></properties><activation><activeByDefault>true</activeByDefault></activation></profile></profiles></project>"#);
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "pom.xml".into();
        c.profile_mode = auto_profile_mode();
        save("/project", &c).unwrap();
        let loaded = load("/project").unwrap().unwrap();
        let info = effective_profile("/project", &loaded);
        assert_eq!((info.value.as_str(), info.source), ("dev", ProfileSource::PomDefault));

        mock.add_file(".idea/workspace.xml", MAVEN_PANEL);
        let mut manual = loaded.clone();
        manual.profile_mode = Some("manual".into());
        manual.profile = "prod".into();
        save("/project", &manual).unwrap();
        let stored = load("/project").unwrap().unwrap();
        assert_eq!(stored.profile, "prod");
        let entries = configs("/project", &stored, &["-javaagent:C:/Echo/echo-agent.jar".into()]).unwrap();
        assert!(entries[0].args.contains(&"-Dspring.profiles.active=prod".into()), "{:?}", entries[0].args);
        assert!(!entries[0].args.iter().any(|a| a.contains("profiles.active=local")), "{:?}", entries[0].args);

        let mut jvm = stored.clone();
        jvm.jvm_args.push("-Dspring.profiles.active=uat".into());
        let info = effective_profile("/project", &jvm);
        assert_eq!((info.value.as_str(), info.source), ("uat", ProfileSource::Jvm));
        let entries = configs("/project", &jvm, &["-javaagent:C:/Echo/echo-agent.jar".into()]).unwrap();
        assert_eq!(entries[0].args.iter().filter(|a| a.contains("spring.profiles.active=")).count(), 1, "{:?}", entries[0].args);
        assert!(entries[0].args.contains(&"-Dspring.profiles.active=uat".into()));
    }

    #[test]
    fn legacy_066_configs_migrate_auto_values_but_keep_explicit_overrides() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        profile_project(&mock);
        let mut legacy = serde_json::to_value(config()).unwrap();
        legacy.as_object_mut().unwrap().remove("profile_mode");
        legacy["engine"] = "debug".into();
        legacy["launch"] = "java".into();
        legacy["pom"] = "pom.xml".into();
        legacy["profile"] = "dev".into();
        host::storage::set(&project_key("/project"), &legacy.to_string()).unwrap();
        let migrated = load("/project").unwrap().unwrap();
        assert_eq!(migrated.profile_mode.as_deref(), Some("auto"));
        assert_eq!(migrated.profile, "local");

        legacy["profile"] = "prod".into();
        host::storage::set(&project_key("/project"), &legacy.to_string()).unwrap();
        let kept = load("/project").unwrap().unwrap();
        assert_eq!(kept.profile_mode.as_deref(), Some("manual"));
        assert_eq!(kept.profile, "prod");
    }

    #[test]
    fn profile_picker_saves_manual_override_and_can_return_to_auto() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        profile_project(&mock);
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "pom.xml".into();
        c.profile_mode = auto_profile_mode();
        save("/project", &c).unwrap();

        mock.answer_next_prompt(Some(&["manual:prod"]));
        let message = Integration.run_command("profile-select", &mock.invocation(), None).unwrap().unwrap();
        assert!(message.contains("prod") && message.contains("手动指定"), "{message}");
        assert!(message.contains("重启") && message.contains("重载 Echo Hot Reload"), "{message}");
        let stored = load("/project").unwrap().unwrap();
        assert_eq!(stored.profile_mode.as_deref(), Some("manual"));
        assert_eq!(stored.profile, "prod");

        mock.answer_next_prompt(Some(&["auto"]));
        Integration.run_command("profile-select", &mock.invocation(), None).unwrap().unwrap();
        let stored = load("/project").unwrap().unwrap();
        assert_eq!(stored.profile_mode.as_deref(), Some("auto"));
        assert_eq!(stored.profile, "local");
    }

    #[test]
    fn console_shows_active_spring_profile_and_its_source() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        profile_project(&mock);
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "pom.xml".into();
        c.profile_mode = auto_profile_mode();
        save("/project", &c).unwrap();
        let view = Integration.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        let marker = html.find("class=\"profile\"").expect("profile card");
        assert!(html[marker..].contains("Spring Profile"));
        assert!(html[marker..].contains("class=\"profile-value\">local</strong>"));
        assert!(html[marker..].contains("跟随 Maven 面板"));
        assert!(html[marker..].contains("data-action=\"profile-select\""));
        assert!(marker < html.find("<section class=\"section\">").unwrap());
    }

    #[test]
    fn panel_interactions_refresh_spring_auto_toggle_and_open_settings() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let status = serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "agent-uuid-9", "state": "ready",
            "updated_at": 1u64, "message": "ready", "request_target": "", "request_seq": 0
        });
        let p = mock.invocation().project().unwrap();
        p.write_file(".echo-agent/status.json", &status.to_string()).unwrap();
        let mut plugin = Integration;
        let view = plugin.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("data-action=\"refresh-spring\""));
        assert!(html.contains("刷新 Spring（当前 Agent）"));
        assert!(html.contains("Agent 最近状态正常"));

        // 面板的「刷新 Spring」按钮直接写请求文件，并由 redefined::refresh_note 渲染回执状态。
        plugin.handle("modules", ViewEvent::Message(r#"{"action":"refresh-spring"}"#.into()), &mock.invocation()).unwrap();
        let request: serde_json::Value = serde_json::from_str(&p.read_file(".echo-agent/refresh-request.json").unwrap()).unwrap();
        assert_eq!(request["target"], "agent-uuid-9");
        let view = plugin.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("Spring 刷新") && html.contains("等待 Agent 刷新回执"), "{html}");
        assert!(mock.notifications().is_empty(), "成功操作留在面板提示，不重复弹 Toast");

        // 自动编译按钮通过面板消息切换状态。
        plugin.handle("modules", ViewEvent::Message(r#"{"action":"auto-toggle"}"#.into()), &mock.invocation()).unwrap();
        let view = plugin.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("已暂停"));
        assert!(mock.notifications().is_empty());

        plugin.handle("modules", ViewEvent::Message(r#"{"action":"open-settings"}"#.into()), &mock.invocation()).unwrap();
        assert_eq!(mock.opened_settings(), vec![None]);

        // 失败操作进入面板错误条并给出可执行按钮；通知是短句 + 命令按钮。
        clear_ui_message("/project");
        host::storage::delete(&project_key("/project")).unwrap();
        plugin.handle("modules", ViewEvent::Message(r#"{"action":"auto-toggle"}"#.into()), &mock.invocation()).unwrap();
        let view = plugin.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("notice error") && html.contains("data-action=\"setup\""), "{html}");
        let failed = mock.notifications_with_actions();
        assert!(failed.iter().any(|n| n.notification.level == openidea_plugin::NotificationLevel::Error && n.actions.iter().any(|a| a.command == "setup")), "{failed:?}");
    }

    #[test]
    fn debug_events_status_file_and_manual_refresh_update_modules_view() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let started = openidea_plugin::Event::Other { kind: "run-started".into(), data: r#"{"id":"app-1","config":"app","debug":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[started], &mock.invocation());
        assert!(mock.refreshed_views().iter().any(|v| v == "modules"), "RunStarted 后应刷新 modules 视图");
        let exited = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"app-1","config":"app","status":0,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[exited], &mock.invocation());
        assert!(mock.refreshed_views().iter().filter(|v| *v == "modules").count() >= 2, "RunExited 后应刷新 modules 视图");
        let changed = openidea_plugin::Event::FilesChanged(openidea_plugin::FilesChanged {
            created: vec![], modified: vec!["/project/.echo-agent/status.json".into()], removed: vec![], ..Default::default()
        });
        let before = mock.refreshed_views().len();
        <Integration as Plugin>::handle_events(&mut Integration, &[changed], &mock.invocation());
        assert!(mock.refreshed_views().len() > before, "status.json 变化后应刷新 modules 视图");

        // 轻量手动更新按钮只刷新视图，不清除已有提示。
        set_ui_message("/project", "error", "保留的错误提示");
        let mut plugin = Integration;
        plugin.handle("modules", ViewEvent::Message(r#"{"action":"refresh-status"}"#.into()), &mock.invocation()).unwrap();
        assert!(mock.refreshed_views().iter().any(|v| v == "modules"));
        assert!(ui_message_banner("/project").contains("保留的错误提示"));
        let view = plugin.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("data-action=\"refresh-status\"") && html.contains("刷新状态"));
        assert!(html.contains("<details class=\"module-fold\" open>"));
        assert!(!html.contains("id=\"module-collapse\""), "少于等于 8 个模块时不渲染空的展开按钮");
        assert!(html.contains("class=\"secondary compile\""));
    }

    #[test]
    fn module_list_renders_collapse_only_for_long_lists() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.add_project("/project");
        let mut c = config();
        for i in 1..9 {
            let mut extra = c.modules[0].clone();
            extra.path = format!("m{i}");
            c.modules.push(extra);
        }
        save("/project", &c).unwrap();
        let view = Integration.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("id=\"module-collapse\""), "超过 8 个模块保留展开按钮");
        assert!(html.contains("<details class=\"module-fold\" open>"));
    }

    #[test]
    fn first_use_discovers_jdk_modules_and_uses_versioned_embedded_agent_without_overwriting_manual() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "build.read"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><artifactId>demo</artifactId></project>");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; @SpringBootApplication public class App {}");
        mock.add_file("lib/src/main/java/demo/Util.java", "package demo; public class Util {}");
        let maven = |pom: &str, dir: &str, aggregated: bool| openidea_plugin::MavenProjectInfo {
            pom: pom.into(), dir: dir.into(), group_id: "demo".into(), artifact_id: "demo".into(), version: "1".into(),
            packaging: "jar".into(), display_name: dir.into(), parent: None, modules: vec![], aggregated,
            plugins: vec![], profiles: vec![], synced: true, stale: false,
        };
        mock.set_maven_projects(vec![maven("pom.xml", "", true), maven("app/pom.xml", "app", false), maven("lib/pom.xml", "lib", false)]);
        mock.set_sdks(vec![openidea_plugin::SdkInfo {
            kind: "jdk".into(), name: "JDK 17".into(), path: "C:/Program Files/Java/jdk-17".into(),
            version: Some("17".into()), source: "project".into(), home: Some("C:/Program Files/Java/jdk-17".into()), active: true,
        }]);
        // 旧无版本 JAR 和项目自带 JAR 均不得被自动加载。
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent.jar", "old jar");
        mock.add_external_file("/project/.echo-agent/echo-agent.jar", "project jar");
        let p = mock.invocation().project().unwrap();
        let c = setup(&p).unwrap();
        assert_eq!(c.engine, "echo");
        assert_eq!(c.modules.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(), vec!["app", "lib"]);
        assert_eq!(c.launch, "maven-boot");
        assert_eq!(java_program("/project"), "C:/Program Files/Java/jdk-17/bin/java.exe");
        let embedded = "/openidea/plugin-data/mock/files/echo-agent-0.23.2.jar";
        assert!(global_agent("/project", &c).unwrap()[0].starts_with(&format!("-javaagent:{embedded}=")));
        assert!(host::fs::read_bytes(embedded).is_ok());
        // 手选路径始终优先，且不会被自动发现写回覆盖。
        mock.set_setting("javaPath", "\"D:/Manual/jdk/bin/java.exe\"");
        assert_eq!(java_program("/project"), "D:/Manual/jdk/bin/java.exe");
        assert_eq!(host::setting_string("javaPath").unwrap(), "D:/Manual/jdk/bin/java.exe");
        mock.set_setting("echoAgentJar", "\"C:/Manual/echo-agent.jar\"");
        assert!(global_agent("/project", &c).unwrap()[0].contains("C:/Manual/echo-agent.jar"));
        // 未手选时内嵌 Agent 自动可用，不需要设置引导。
        let mock2 = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "build.read"]);
        mock2.add_project("/project");
        assert_eq!(new_engine().unwrap(), "echo");
    }

    fn echo_host_program_config() -> Config {
        let mut c = config();
        c.engine = "echo".into();
        c.launch = "java".into();
        c.java_args = vec!["-jar".into(), "app.jar".into()];
        c
    }

    #[test]
    fn echo_jbr_same_path_uses_hotswap_program_alias_for_app_check_and_javac() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.set_setting("javaPath", "\"C:\\\\JBR-17\\\\bin\\\\java.exe\"");
        mock.set_setting("hotswapJbr", "\"c:/jbr-17/bin/java.exe\"");
        let c = echo_host_program_config();
        save("/project", &c).unwrap();
        assert_eq!(java_program("/project"), "C:/JBR-17/bin/java.exe", "实际路径必须保留用于 JBR 检测与依赖缓存");
        let agent = global_agent("/project", &c).unwrap();
        let entries = configs("/project", &c, &agent).unwrap();
        let app = entries.iter().find(|e| e.id == "app").unwrap();
        let javac = entries.iter().find(|e| e.id == "javac").unwrap();
        assert_eq!(app.program, hotswap::PROGRAM);
        assert_eq!(javac.program, hotswap::PROGRAM);
        let list = run_configuration_list("/project");
        let check = list.iter().find(|e| e.id == "agent-check").unwrap();
        assert_eq!(check.program, hotswap::PROGRAM);
        assert_eq!(entries.iter().find(|e| e.id == "deps").unwrap().program, "mvn", "deps 仍走 Maven");
    }

    #[test]
    fn ordinary_jdk_even_same_path_keeps_actual_program() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let jdk = "C:/Program Files/Java/jdk-17/bin/java.exe";
        mock.set_setting("javaPath", &format!("\"{jdk}\""));
        mock.set_setting("hotswapJbr", &format!("\"{jdk}\""));
        let c = echo_host_program_config();
        save("/project", &c).unwrap();
        let agent = global_agent("/project", &c).unwrap();
        let entries = configs("/project", &c, &agent).unwrap();
        assert_eq!(entries.iter().find(|e| e.id == "app").unwrap().program, jdk);
        assert_eq!(entries.iter().find(|e| e.id == "javac").unwrap().program, jdk);
        assert_eq!(run_configuration_list("/project").iter().find(|e| e.id == "agent-check").unwrap().program, jdk);
    }

    #[test]
    fn custom_java_path_different_from_hotswap_jbr_keeps_actual_program() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let java = "C:/custom/jbr-17/bin/java.exe";
        mock.set_setting("javaPath", &format!("\"{java}\""));
        mock.set_setting("hotswapJbr", "\"D:/dev/jbr-17/bin/java.exe\"");
        let c = echo_host_program_config();
        save("/project", &c).unwrap();
        let agent = global_agent("/project", &c).unwrap();
        let entries = configs("/project", &c, &agent).unwrap();
        assert_eq!(entries.iter().find(|e| e.id == "app").unwrap().program, java);
        assert_eq!(entries.iter().find(|e| e.id == "javac").unwrap().program, java);
        assert_eq!(run_configuration_list("/project").iter().find(|e| e.id == "agent-check").unwrap().program, java);
    }

    #[test]
    fn check_direct_run_error_keeps_chinese_hint_without_overwriting() {
        let mock = MockHost::install().with_capabilities(&["storage"]);
        mock.set_setting("javaPath", "\"C:/jbr-17/bin/java.exe\"");
        mock.set_setting("hotswapJbr", "\"C:/jbr-17/bin/java.exe\"");
        let c = echo_host_program_config();
        let original = "not found: no owned run configuration with this id";
        let jbr = check_start_error("/project", &c, Error::NotFound(original.into())).to_string();
        assert!(jbr.contains("未找到运行配置。请刷新配置并检查 hotswap-java 授权。"), "{jbr}");
        assert!(!jbr.contains(original), "返回值不应被英文原错误覆盖: {jbr}");
        assert!(mock.logs().iter().any(|(_, line)| line.contains(original)), "原错误必须写入日志");
        mock.set_setting("javaPath", "\"C:/Program Files/Java/jdk-17/bin/java.exe\"");
        mock.set_setting("hotswapJbr", "\"C:/Program Files/Java/jdk-17/bin/java.exe\"");
        let java = check_start_error("/project", &c, Error::NotFound(original.into())).to_string();
        assert!(java.contains("未找到运行配置。请刷新配置并检查 Java 授权。"), "{java}");
        assert!(!java.contains("hotswap-java") && !java.contains(original), "{java}");
    }

    #[test]
    fn empty_state_shows_primary_setup_action_without_four_step_tutorial() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.add_project("/project");
        let view = Integration.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("data-action=\"setup\"") && html.contains("初始化项目"));
        assert!(!html.contains("quickstart") && !html.contains("快速开始"), "empty state must not contain verbose tutorial: {html}");
    }

    #[test]
    fn success_event_only_updates_status_and_never_auto_writes_request() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        save("/project", &c).unwrap();
        let p = mock.invocation().project().unwrap();
        let status = serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "agent-uuid-1", "state": "ready",
            "updated_at": 1u64, "message": "ready", "request_target": "", "request_seq": 0, "host_session": "dbg-1"
        });
        p.write_file(".echo-agent/status.json", &status.to_string()).unwrap();
        let event = openidea_plugin::Event::Other {
            kind: "java-classes-redefined".into(),
            data: r#"{"session":"dbg-1","config":"app","classes":["com.a.Foo"],"error":null}"#.into(),
        };
        <Integration as Plugin>::handle_events(&mut Integration, &[event], &mock.invocation());
        let notes = mock.notifications();
        assert!(notes.is_empty(), "正常 Java 重定义成功只更新状态，不弹提示: {notes:?}");
        let note = crate::redefined::refresh_note("/project");
        assert!(note.contains("[仅 JVM 已更新]") && note.contains("刷新 Spring（当前 Agent）"), "{note}");
        assert!(!p.exists(".echo-agent/refresh-request.json").unwrap(), "即使 host_session 相同也不自动写请求");
    }

    #[test]
    fn run_command_blocks_rapid_double_click_and_allows_retry_after_failure() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "process:java"]);
        mock.add_project("/project");
        mock.set_setting("agentLibrary", "\"C:/JRebel/jrebel.jar\"");
        let mut c = config();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![openidea_plugin::PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() }]);
        let invocation = mock.invocation();

        let first = Integration.run_command("run", &invocation, None).unwrap().unwrap();
        assert!(first.contains("已请求运行服务"), "{first}");
        assert_eq!(mock.configuration_runs().len(), 1);
        assert!(mock.status_items()["auto"].text.contains("运行请求中"));
        assert!(mock.status_items()["auto"].text.contains("自动开"));
        assert!(ui_message_banner("/project").contains("已请求运行服务"));

        let second = Integration.run_command("run", &invocation, None).unwrap().unwrap();
        assert!(second.contains("重复点击"), "{second}");
        assert_eq!(mock.configuration_runs().len(), 1, "快速双击不能重复启动服务");

        let started = openidea_plugin::Event::Other { kind: "run-started".into(), data: r#"{"id":"mock-run-0","config":"app","debug":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[started], &invocation);
        assert!(mock.status_items()["auto"].text.contains("运行中"));
        let third = Integration.run_command("run", &invocation, None).unwrap().unwrap();
        assert!(third.contains("正在启动或运行中"), "{third}");
        assert_eq!(mock.configuration_runs().len(), 1);

        let failed = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"mock-run-0","config":"app","status":1,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[failed], &invocation);
        let text = mock.status_items()["auto"].text.clone();
        assert!(!text.contains("运行中") && text.contains("自动开"), "失败后状态栏应回落: {text}");
        assert!(mock.notifications_with_actions().iter().any(|n| n.actions.iter().any(|a| a.command == "run")));
        assert!(ui_message_banner("/project").contains("运行服务异常退出"));

        let retry = Integration.run_command("run", &invocation, None).unwrap().unwrap();
        assert!(retry.contains("已请求运行服务"), "{retry}");
        assert_eq!(mock.configuration_runs().len(), 2, "失败后必须可重试");
        let stopped = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"mock-run-1","config":"app","status":0,"killed":true}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[stopped], &invocation);
        let text = mock.status_items()["auto"].text.clone();
        assert!(!text.contains("运行中") && text.contains("自动开"), "{text}");
    }

    #[test]
    fn auto_toggle_updates_real_switch_state_every_click_without_duplicate_notifications() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        mock.add_project("/project");
        let c = config();
        save("/project", &c).unwrap();
        let invocation = mock.invocation();
        let before = mock.refreshed_views().iter().filter(|v| *v == "modules").count();

        let off = Integration.run_command("auto-toggle", &invocation, None).unwrap().unwrap();
        assert!(off.contains("自动关"), "{off}");
        assert!(mock.status_items()["auto"].text.contains("自动关"), "{}", mock.status_items()["auto"].text);
        assert_eq!(mock.notifications().len(), 0, "切换成功不弹重复通知");
        assert!(mock.refreshed_views().iter().filter(|v| *v == "modules").count() > before);
        assert!(ui_message_banner("/project").contains("自动编译已暂停"));
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"button-state\">已暂停</span>"));

        let on = Integration.run_command("auto-toggle", &invocation, None).unwrap().unwrap();
        assert!(on.contains("自动开"), "{on}");
        assert!(mock.status_items()["auto"].text.contains("自动开"), "{}", mock.status_items()["auto"].text);
        assert_eq!(mock.notifications().len(), 0, "连续切换仍不弹重复通知");
        // 已成功编译过时，状态栏仍必须显示真实开关状态，而不是只剩时间。
        let raw = host::storage::get(&format!("auto:{}", project_key("/project"))).unwrap().unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        value["last_compile_at"] = serde_json::json!(1_700_000_000_000u64);
        host::storage::set(&format!("auto:{}", project_key("/project")), &value.to_string()).unwrap();
        auto::refresh_status("/project").unwrap();
        let text = mock.status_items()["auto"].text.clone();
        assert!(text.contains("自动开") && text.contains("Echo Hot Reload: "), "{text}");
    }

    #[test]
    fn panel_buttons_expose_busy_state_and_accessible_motion_safe_styles() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read", "ide.commands", "process:mvn"]);
        mock.add_project("/project");
        let c = config();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![openidea_plugin::PluginRunConfiguration { id: "compile".into(), program: "mvn".into(), ..Default::default() }]);
        mock.on_command("file.save", |_| Ok(None));
        let invocation = mock.invocation();
        let p = invocation.project().unwrap();
        assert!(auto::manual(&p, &c).unwrap().is_some());
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"secondary compile busy\" disabled aria-busy=\"true\""), "{html}");
        assert!(html.contains("<span>编译中</span>"));
        assert!(html.contains("class=\"primary run\""));
        assert!(html.contains("class=\"auto-toggle active busy\" aria-pressed=\"true\" aria-busy=\"true\""));
        for css in ["button:active", "button:focus-visible", "button.busy::after", "prefers-reduced-motion:reduce", "button:hover"] {
            assert!(html.contains(css), "panel CSS missing {css}");
        }
        for css in [
            ".panel button.primary{grid-column:1/-1;min-height:38px;border-color:transparent;background:var(--openidea-accent);color:var(--openidea-fg-on-accent)",
            ".panel button.primary:hover:not(:disabled){background:var(--openidea-accent);color:var(--openidea-fg-on-accent);border-color:transparent",
            ".panel button.primary:active:not(:disabled){background:var(--openidea-accent);color:var(--openidea-fg-on-accent);border-color:transparent",
            ".panel button.primary:disabled{background:var(--openidea-accent);color:var(--openidea-fg-on-accent);border-color:transparent;opacity:1",
        ] {
            assert!(html.contains(css), "primary button CSS must keep solid accent and readable text: {css}");
        }
        assert!(!html.contains("#15803D") && !html.contains("#6D28D9"), "panel must use theme variables, not icon hex colours");

        let failed = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"mock-run-0","config":"compile","status":1,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[failed], &invocation);
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"secondary compile\""), "失败后编译按钮必须恢复可重试: {html}");
        assert!(html.contains("<span>编译更新</span>"));
        assert!(html.contains("class=\"auto-toggle active\" aria-pressed=\"true\" aria-busy=\"false\""));
    }

    #[test]
    fn run_command_host_refusal_clears_pending_and_panel_is_retryable() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events"]);
        mock.add_project("/project");
        mock.set_setting("agentLibrary", "\"C:/JRebel/jrebel.jar\"");
        let mut c = config();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![openidea_plugin::PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() }]);
        let invocation = mock.invocation();
        let err = Integration.run_command("run", &invocation, None).unwrap_err().to_string();
        assert!(err.contains("process:java") || err.contains("permission"), "{err}");
        let raw = host::storage::get(&format!("auto:{}", project_key("/project"))).unwrap().unwrap();
        let state: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(state["pending_run"].is_null(), "宿主拒绝启动后必须清除请求占位");
        assert_eq!(state["last_run_ok"], serde_json::json!(false));
        let text = mock.status_items()["auto"].text.clone();
        assert!(text.contains("自动开") && !text.contains("运行请求中") && !text.contains("运行中"), "{text}");
        let tooltip = mock.status_items()["auto"].tooltip.clone().unwrap_or_default();
        assert!(tooltip.contains("上次运行失败，可重试"), "{tooltip}");
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"primary run\"") && !html.contains("primary run busy"), "{html}");
        assert!(ui_message_banner("/project").contains("运行服务请求失败") || ui_message_banner("/project").contains("process:java"));
    }

    #[test]
    fn debug_java_run_command_packages_missing_target_jar_before_starting_once() {
        let mock = MockHost::install().with_capabilities(&[
            "project.read", "project.write", "storage", "events", "editor.read", "ide.commands", "process:mvn", "process:java",
        ]);
        mock.add_project("/project");
        mock.add_file("ruoyi-admin/pom.xml", "<project><artifactId>oaV2-server-admin</artifactId></project>");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "ruoyi-admin/pom.xml".into();
        c.java_args = vec!["-jar".into(), "ruoyi-admin/target/oaV2-server-admin.jar".into()];
        c.jvm_args.clear();
        c.compile_args = vec!["-pl".into(), "ruoyi-admin".into(), "-am".into(), "-Pdev".into(), "-DskipTests".into(), "compile".into()];
        save("/project", &c).unwrap();
        set_debug_run_configurations(&mock, vec![
            openidea_plugin::PluginRunConfiguration { id: "package".into(), program: "mvn".into(), ..Default::default() },
            openidea_plugin::PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() },
        ]);
        let invocation = mock.invocation();

        let message = Integration.run_command("run-idle", &invocation, None).unwrap().unwrap();
        assert!(message.contains("正在自动重打"), "{message}");
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package"]);
        let id = auto::view_activity("/project").unwrap();
        assert!(id.packaging && !id.running);

        let done = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"mock-run-0","config":"package","status":0,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[done], &invocation);
        assert_eq!(mock.configuration_runs().len(), 1, "目标 JAR 不存在时不能启动 app");
        let banner = ui_message_banner("/project");
        assert!(banner.contains("/project/ruoyi-admin/target/oaV2-server-admin.jar") && banner.contains("重新运行"), "{banner}");
        let retry = Integration.run_command("run-preparing", &invocation, None).unwrap().unwrap();
        assert!(retry.contains("正在自动重打"), "{retry}");
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package", "package"]);
        mock.add_file("ruoyi-admin/target/oaV2-server-admin.jar", "jar");
        let done = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"mock-run-1","config":"package","status":1,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[done], &invocation);
        assert_eq!(mock.configuration_runs().len(), 2, "失败退出仍不能启动 app");
        let retry = Integration.run_command("run-running", &invocation, None).unwrap().unwrap();
        assert!(retry.contains("正在自动重打"), "{retry}");
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package", "package", "package"]);
        let ok = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"mock-run-2","config":"package","status":0,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[ok.clone()], &invocation);
        assert_eq!(mock.configuration_runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), vec!["package", "package", "package", "app"]);
        let runs = mock.configuration_runs();
        assert!(runs.iter().filter(|r| r.1 == "package").all(|r| !r.3), "package 辅助命令不调试");
        assert!(runs.last().is_some_and(|r| r.3), "package 后的 app 入口必须请求 Java 调试器");
        <Integration as Plugin>::handle_events(&mut Integration, &[ok], &invocation);
        assert_eq!(mock.configuration_runs().len(), 4, "重复完成事件不能启动两次 app");
    }

    #[test]
    fn panel_resync_entry_and_auto_toggle_keyboard_click_feedback_are_rendered() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events"]);
        mock.add_project("/project");
        save("/project", &config()).unwrap();
        persist_auto(&mock, &serde_json::json!({
            "enabled": true,
            "manual_override": true,
            "running": "stuck-build",
            "compile_requested": true,
            "app_running": "stuck-app",
            "pending_run": "stuck-pending"
        }));
        let mut plugin = Integration;
        let invocation = mock.invocation();
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("data-action=\"resync-state\"") && html.contains("重新同步"), "{html}");
        assert!(html.contains("title=\"清除本地卡住的请求/忙态并重读状态文件；不会停止正在运行的进程\""));
        for marker in [
            "addEventListener('keydown'",
            "e.key==='Enter'",
            "e.key===' '",
            "e.key==='Spacebar'",
            "action==='auto-toggle'",
            "state.textContent='处理中'",
            "b.dataset.pending='1'",
            "b.classList.add('busy')",
            "b.setAttribute('aria-busy','true')",
        ] {
            assert!(html.contains(marker), "panel JS missing {marker}: {html}");
        }
        assert!(html.contains("class=\"secondary compile busy\" disabled aria-busy=\"true\""));
        assert!(html.contains("class=\"primary run busy\" disabled aria-busy=\"true\""));

        plugin.handle("modules", ViewEvent::Message(r#"{"action":"resync-state"}"#.into()), &invocation).unwrap();
        let raw = host::storage::get(&format!("auto:{}", project_key("/project"))).unwrap().unwrap();
        let state: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(state["running"].is_null() && state["compile_requested"] == serde_json::json!(false));
        assert!(state["app_running"].is_null() && state["pending_run"].is_null());
        assert!(mock.stopped_runs().is_empty(), "面板重新同步不能终止任何运行");
        assert!(ui_message_banner("/project").contains("未停止"));
    }

    fn legacy_fixture() -> (MockHost, Config) {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events"]);
        mock.add_project("/project");
        mock.set_setting("echoAgentJar", "\"C:/Old/echo-agent-0.7.0.jar\"");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let p = mock.invocation().project().unwrap();
        p.write_file(".echo-agent/status.json", &serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "legacy-uuid-detail", "pid": "1234",
            "state": "ready", "updated_at": 1_700_000_000_000u64, "last_reload_at": 0, "reload_count": 0,
            "pending_failures": 0, "pending_restart": false, "failures": {}, "class": "spring",
            "message": "legacy raw error: boom"
        }).to_string()).unwrap();
        (mock, c)
    }

    #[test]
    fn legacy_agent_panel_shows_concise_action_and_builtin_preference_is_per_project() {
        let (mock, c) = legacy_fixture();
        let invocation = mock.invocation();
        let p = invocation.project().unwrap();
        let mut plugin = Integration;
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"status warn\"") && html.contains("<span class=\"status-label\">Agent 版本过旧</span>"), "旧协议不能显示正常: {html}");
        assert!(!html.contains("Agent 最近状态正常"), "旧协议不能报正常: {html}");
        assert!(html.contains("data-action=\"use-builtin-agent\"") && html.contains("使用内置 Agent"), "{html}");
        assert!(!html.contains("旧版 refresh-only 协议") && !html.contains("缺少刷新回执字段"), "旧协议面板只显示简短提示: {html}");
        assert!(!html.contains("data-action=\"refresh-spring\""), "旧协议不提供发请求入口: {html}");
        assert!(html.contains("<details class=\"refresh-detail\">") && html.contains("UUID：legacy-uuid-detail") && html.contains("原始错误：legacy raw error: boom"), "{html}");
        assert!(html.contains("原手选路径：C:/Old/echo-agent-0.7.0.jar"), "路径只放在折叠详情: {html}");
        assert!(!html.contains("<div class=\"notice\""), "新鲜未切换 fixture 不应带上次操作残留: {html}");
        std::fs::create_dir_all("target/ui-check").unwrap();
        std::fs::write("target/ui-check/panel-legacy-agent.html", &html).unwrap();
        // 点击前启动参数仍使用原手选路径。
        assert!(global_agent("/project", &c).unwrap()[0].contains("C:/Old/echo-agent-0.7.0.jar"));

        plugin.handle("modules", ViewEvent::Message(r#"{"action":"use-builtin-agent"}"#.into()), &invocation).unwrap();
        let banner = ui_message_banner("/project");
        assert!(banner.contains("已选内置 Agent · 请重载插件并重启服务") && !banner.contains("C:/Old/echo-agent-0.7.0.jar"), "{banner}");
        assert_eq!(host::setting_string("echoAgentJar").unwrap(), "C:/Old/echo-agent-0.7.0.jar", "原手选路径必须保留");
        let builtin = global_agent("/project", &c).unwrap()[0].clone();
        assert!(builtin.starts_with("-javaagent:/openidea/plugin-data/mock/files/echo-agent-0.23.2.jar="), "{builtin}");
        assert!(global_agent("/other", &c).unwrap()[0].contains("C:/Old/echo-agent-0.7.0.jar"), "只影响当前项目");
        assert!(!p.exists(".echo-agent/refresh-request.json").unwrap(), "旧进程禁止发送刷新请求");
        let err = Integration.run_command("refresh-spring", &invocation, None).unwrap_err().to_string();
        assert!(err.contains("Agent 版本过旧") && !p.exists(".echo-agent/refresh-request.json").unwrap(), "{err}");
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("data-action=\"restore-agent\"") && html.contains("恢复原设置"), "{html}");
        assert!(html.contains("<span class=\"status-label\">已选内置 Agent · 请重载插件并重启服务</span>"), "{html}");
        assert!(html.contains("<span>等待重启</span>"), "切换后旧进程应提示等待重启: {html}");
        assert!(html.contains("原手选路径：C:/Old/echo-agent-0.7.0.jar"), "路径只放在折叠详情: {html}");
        assert!(!html.contains("<div class=\"notice\" role=\"status\"><span>已选内置 Agent · 请重载插件并重启服务</span></div>"), "状态卡已显示同一提示，不再重复通知: {html}");
        assert_eq!(html.matches("已选内置 Agent · 请重载插件并重启服务").count(), 1, "等待提示只保留在状态卡: {html}");
        std::fs::write("target/ui-check/panel-builtin-switched.html", &html).unwrap();

        plugin.handle("modules", ViewEvent::Message(r#"{"action":"restore-agent"}"#.into()), &invocation).unwrap();
        let banner = ui_message_banner("/project");
        assert!(banner.contains("已恢复原设置 · 请重载插件并重启服务") && !banner.contains("C:/Old/echo-agent-0.7.0.jar"), "{banner}");
        assert!(global_agent("/project", &c).unwrap()[0].contains("C:/Old/echo-agent-0.7.0.jar"));
        assert_eq!(host::setting_string("echoAgentJar").unwrap(), "C:/Old/echo-agent-0.7.0.jar");

        // 恢复后仍是旧进程：头部回到未切换短提示，路径继续只在详情。
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("<span class=\"status-label\">Agent 版本过旧</span>") && html.contains("data-action=\"use-builtin-agent\""), "{html}");
        assert!(html.contains("已恢复原设置 · 请重载插件并重启服务") && !html.contains("恢复当前项目的原 Agent 设置：C:/Old"), "{html}");
        assert!(html.contains("<div class=\"notice\" role=\"status\"><span>已恢复原设置 · 请重载插件并重启服务</span></div>"), "恢复原设置提示保留: {html}");
        assert!(html.contains("原手选路径：C:/Old/echo-agent-0.7.0.jar"), "{html}");

        // 再次切换内置后，用新版 Agent 的真实回执字段覆盖状态：等待提示消失，但恢复入口保留。
        plugin.handle("modules", ViewEvent::Message(r#"{"action":"use-builtin-agent"}"#.into()), &invocation).unwrap();
        p.write_file(".echo-agent/status.json", &serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "new-agent-uuid", "pid": "5678",
            "state": "ready", "updated_at": 1_700_000_000_001u64, "last_reload_at": 0, "reload_count": 0,
            "pending_failures": 0, "pending_restart": false, "failures": {}, "class": "spring",
            "message": "ready", "request_target": "", "request_seq": 0
        }).to_string()).unwrap();
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("<span class=\"status-label\">Agent 最近状态正常</span>"), "新版生效后恢复正常: {html}");
        assert!(!html.contains("等待重启") && !html.contains("请重载插件并重启服务"), "新版生效后不残留等待: {html}");
        assert!(html.contains("data-action=\"restore-agent\"") && html.contains("恢复原设置"), "新版生效后仍保留恢复入口: {html}");
        assert!(html.contains("已选内置 Agent · 已生效") && html.contains("原手选路径：C:/Old/echo-agent-0.7.0.jar"), "{html}");
        assert_eq!(ui_message_banner("/project"), "", "旧等待提示不残留");
        assert!(mock.stopped_runs().is_empty(), "面板操作不停止运行中的服务");
    }

    #[test]
    fn waiting_restart_clears_when_new_agent_runs_and_restore_entry_stays() {
        let (mock, _) = legacy_fixture();
        let invocation = mock.invocation();
        let p = invocation.project().unwrap();
        let mut plugin = Integration;
        plugin.handle("modules", ViewEvent::Message(r#"{"action":"use-builtin-agent"}"#.into()), &invocation).unwrap();
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("<span>等待重启</span>") && html.contains("已选内置 Agent · 请重载插件并重启服务"), "{html}");
        assert_eq!(html.matches("已选内置 Agent · 请重载插件并重启服务").count(), 1, "状态卡与通知不重复: {html}");

        p.write_file(".echo-agent/status.json", &serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "new-agent-uuid", "pid": "5678",
            "state": "ready", "updated_at": 1_700_000_000_001u64, "last_reload_at": 0, "reload_count": 0,
            "pending_failures": 0, "pending_restart": false, "failures": {}, "class": "spring",
            "message": "ready", "request_target": "", "request_seq": 0
        }).to_string()).unwrap();
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(!html.contains("等待重启") && !html.contains("请重载插件并重启服务"), "新版生效后不残留等待: {html}");
        assert!(html.contains("Agent 最近状态正常") && html.contains("data-action=\"restore-agent\"") && html.contains("已选内置 Agent · 已生效"), "{html}");
        assert!(!mock.stopped_runs().iter().any(|r| r == "mock-run-0"), "不干预真实服务运行状态");
    }

    #[test]
    fn stable_running_is_not_busy_and_top_state_syncs_on_start_failure_toggle_and_reload() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read", "process:java"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        mock.set_run_configurations(vec![openidea_plugin::PluginRunConfiguration { id: "app".into(), program: "java".into(), ..Default::default() }]);
        set_debug_app_execution(&mock);
        let invocation = mock.invocation();
        let first = Integration.run_command("run", &invocation, None).unwrap().unwrap();
        assert!(first.contains("已请求运行服务"), "{first}");
        assert!(mock.configuration_runs()[0].3, "Debug 引擎 app 入口必须请求 Java 调试器");
        context_is(&mock, "run-state", ContextValue::Text("preparing".into()));
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"primary run busy\" disabled aria-busy=\"true\""), "{html}");

        let started = openidea_plugin::Event::Other { kind: "run-started".into(), data: r#"{"id":"mock-run-0","config":"app","debug":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[started], &invocation);
        context_is(&mock, "run-state", ContextValue::Text("running".into()));
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"primary run\""), "稳定运行不转圈: {html}");
        assert!(!html.contains("primary run busy"), "稳定运行不能保持 busy: {html}");
        assert!(html.contains("class=\"status ok\"") && html.contains("运行中"), "{html}");
        assert!(html.contains("Debug 宿主重定义 · 暂无成功记录") || !html.contains("运行中 · 运行中"), "{html}");
        let status_card = html.split("<div class=\"status ").nth(1).and_then(|s| s.split("<section").next()).unwrap_or("");
        assert_eq!(status_card.matches("运行中").count(), 1, "状态卡内不应重复堆叠运行提示: {status_card}");
        assert!(!html.contains("运行中 · 运行中"), "{html}");
        let text = mock.status_items()["auto"].text.clone();
        assert!(text.contains("运行中 · 自动开"), "{text}");

        let off = Integration.run_command("auto-toggle", &invocation, None).unwrap().unwrap();
        assert!(off.contains("自动关"), "{off}");
        context_is(&mock, "auto-enabled", ContextValue::Flag(false));
        assert!(mock.status_items()["auto"].text.contains("自动关"));
        assert_eq!(mock.notifications().len(), 0);

        let failed = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"mock-run-0","config":"app","status":1,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[failed], &invocation);
        context_is(&mock, "run-state", ContextValue::Text("idle".into()));
        context_is(&mock, "compile-state", ContextValue::Text("idle".into()));
        context_is(&mock, "auto-enabled", ContextValue::Flag(false));
        let text = mock.status_items()["auto"].text.clone();
        assert!(!text.contains("运行中") && text.contains("自动关"), "{text}");

        let raw = host::storage::get(&format!("auto:{}", project_key("/project"))).unwrap().unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        value["manual_override"] = serde_json::json!(true);
        value["app_running"] = serde_json::json!("mock-run-0");
        value["tracked_by"] = serde_json::json!(auto::current_instance_id());
        host::storage::set(&format!("auto:{}", project_key("/project")), &value.to_string()).unwrap();
        host::storage::set("auto-active-root", "/project").unwrap();
        auto::restore_global_status();
        assert_eq!(mock.status_items()["auto"].text, "Echo Hot Reload", "重载后无归属全局保持中性");
        assert!(mock.context_keys().get("run-state").is_none());
        assert!(mock.context_keys().get("auto-enabled").is_none());
        // 窗口拿到具体项目后，才把该项目状态发布到该窗口。
        auto::refresh_status("/project").unwrap();
        context_is(&mock, "run-state", ContextValue::Text("running".into()));
        context_is(&mock, "auto-enabled", ContextValue::Flag(true));
        assert!(mock.status_items()["auto"].text.contains("运行中 · 自动开"));
    }

    #[test]
    fn render_does_not_write_status_bar_while_command_events_still_publish() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "pom.xml".into();
        save("/project", &c).unwrap();
        persist_auto(&mock, &serde_json::json!({ "enabled": true, "last_compile_ok": true }));
        let invocation = mock.invocation();
        let mut plugin = Integration;
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("Echo Hot Reload"), "{html}");
        assert!(!mock.status_items().contains_key("auto"), "render 不得写状态栏: {:?}", mock.status_items());
        assert!(mock.context_keys().contains_key("run-state"), "工具栏上下文仍可同步");

        // 命令事件仍保留状态栏与上下文发布。
        Integration.run_command("auto-toggle", &invocation, None).unwrap();
        assert!(mock.status_items().contains_key("auto"), "命令事件仍应刷新状态栏");
        assert!(mock.context_keys().contains_key("run-state"), "命令事件仍应发布上下文");
    }

    #[test]
    fn slow_event_log_reports_event_types_and_elapsed_ms() {
        let mock = MockHost::install();
        let events = vec![
            openidea_plugin::Event::FileSaved("/project/a.java".into()),
            openidea_plugin::Event::FileSaved("/project/b.java".into()),
            openidea_plugin::Event::Timer("t".into()),
        ];
        assert_eq!(event_types_summary(&events), "file-saved,timer");
        log_slow_event_handling(&events, EVENT_SLOW_MS - 1);
        assert!(mock.logs().is_empty(), "未达阈值不写慢日志");
        let elapsed = EVENT_SLOW_MS + 37;
        log_slow_event_handling(&events, elapsed);
        let logs = mock.logs();
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert!(
            logs[0].1.contains(&format!("{elapsed}ms")) && logs[0].1.contains("file-saved") && logs[0].1.contains("timer"),
            "{logs:?}"
        );
    }

    #[test]
    fn render_real_panel_html_to_target_ui_check_for_offline_verification() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = "pom.xml".into();
        save("/project", &c).unwrap();
        persist_auto(&mock, &serde_json::json!({
            "enabled": true,
            "manual_override": true,
            "last_compile_ok": true,
            "last_compile_at": 1_700_000_000_000u64,
            "last_compile_ms": 2345,
            "last_run_ok": true
        }));
        let invocation = mock.invocation();
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("自动编译") && html.contains("重新同步") && html.contains("编译完成"));
        std::fs::create_dir_all("target/ui-check").unwrap();
        std::fs::write("target/ui-check/panel.html", &html).unwrap();

        // 再保存一份失败/卡忙状态，供独立验证状态栏语义与按钮忙态。
        persist_auto(&mock, &serde_json::json!({
            "enabled": false,
            "manual_override": false,
            "last_compile_ok": false
        }));
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("编译失败") && html.contains("已暂停"));
        std::fs::write("target/ui-check/panel-failed.html", &html).unwrap();
    }

    #[test]
    fn render_actual_compile_issue_panel_html_to_target_ui_check() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        mock.set_project_root(Some("/project"));
        let c = config();
        save("/project", &c).unwrap();
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        let p = mock.invocation().project().unwrap();
        let message = auto::check(&p, "/project", &c).unwrap();
        assert!(message.contains("编译产物异常") && message.contains("app"), "{message}");
        let mut plugin = Integration;
        let invocation = mock.invocation();
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"compile-issues\"") && html.contains("编译产物异常（1）"), "{html}");
        assert!(html.contains("issue-module\">app</span>") && html.contains("classes 目录不存在"), "{html}");
        assert!(html.contains("data-action=\"compile-repair\"") && html.contains("一键修复"), "{html}");
        assert!(html.contains("data-action=\"compile-check\"") && html.contains("检查编译产物"), "{html}");
        assert!(html.contains("action==='compile-check'") && html.contains("action==='compile-repair'"), "{html}");
        std::fs::create_dir_all("target/ui-check").unwrap();
        std::fs::write("target/ui-check/panel-compile-issues-0.16.0.html", &html).unwrap();

        mock.add_file("app/target/classes/demo/App.class", "cafe");
        mock.add_dir("app/target/classes");
        plugin.handle("modules", ViewEvent::Message(r#"{"action":"compile-check"}"#.into()), &invocation).unwrap();
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(!html.contains("class=\"compile-issues\""), "{html}");
        assert!(html.contains("编译产物检查通过"), "{html}");
    }

    #[test]
    fn render_stale_package_panel_html_to_target_ui_check() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        mock.set_project_root(Some("/project"));
        let c = config();
        save("/project", &c).unwrap();
        let source = "app/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java";
        let old_class = "app/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class";
        let new_class = "app/target/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class";
        mock.add_file(source, "package org.dromara.system.service.impl; public class TemplateConstructionServiceImpl {}");
        mock.add_dir("app/target/classes");
        mock.add_file(old_class, "old");
        mock.add_file(new_class, "new");
        let p = mock.invocation().project().unwrap();
        let message = auto::check(&p, "/project", &c).unwrap();
        assert!(message.contains("同名迁包残留") && message.contains(old_class) && message.contains(new_class), "{message}");
        let mut plugin = Integration;
        let invocation = mock.invocation();
        let view = plugin.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("issue-module\">app</span>"), "{html}");
        assert!(html.contains(old_class) && html.contains(new_class), "{html}");
        assert!(html.contains("data-action=\"compile-repair\"") && html.contains("一键修复"), "{html}");
        std::fs::create_dir_all("target/ui-check").unwrap();
        std::fs::write("target/ui-check/panel-stale-package-0.16.0.html", &html).unwrap();
    }

    #[test]
    fn debug_configs_generate_exploded_argfile_when_deps_cp_exists() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "build.read"]);
        mock.add_project("/project");
        mock.add_file(".echo-agent/deps.cp", "/deps/a.jar:/deps/b.jar:/project/common/target/classes");
        let p = mock.invocation().project().unwrap();
        let mut c = config();
        c.engine = "echo".into();
        c.launch = "java".into();
        c.java_args = vec!["-jar".into(), "app/target/app.jar".into()];
        let mut common = c.modules[0].clone();
        common.path = "common".into();
        c.modules.push(common);
        let mut disabled = c.modules[0].clone();
        disabled.path = "disabled".into();
        disabled.enabled = false;
        c.modules.push(disabled);
        let key = exploded::fingerprint(&p, "/project", &c);
        exploded::write_meta(&p, &exploded::Meta { key, main_class: "demo.App".into() }).unwrap();
        let entries = configs("/project", &c, &["-javaagent:/project/echo-agent.jar".to_string()]).unwrap();
        let argfile = p.read_file(exploded::ARGFILE).unwrap();
        assert!(argfile.contains("-javaagent:/project/echo-agent.jar\n"), "{argfile}");
        assert!(argfile.contains("-cp \"/project/app/target/classes:/project/common/target/classes:/deps/a.jar:/deps/b.jar\"\n"), "{argfile}");
        assert!(argfile.contains("\ndemo.App\n"), "{argfile}");
        assert!(!argfile.contains("/project/disabled/target/classes"), "{argfile}");
        let cp_argfile = p.read_file(exploded::CLASSPATH_ARGFILE).unwrap();
        assert!(cp_argfile.contains("-XX:TieredStopAtLevel=1\n"), "{cp_argfile}");
        assert!(cp_argfile.ends_with("-cp \"/project/app/target/classes:/project/common/target/classes:/deps/a.jar:/deps/b.jar\"\n"), "{cp_argfile}");
        let app = entries.iter().find(|e| e.id == "app").unwrap();
        assert!(app.args.contains(&"-javaagent:/project/echo-agent.jar".to_string()), "{:?}", app.args);
        assert!(app.args.contains(&"@/project/.echo-agent/classpath.argfile".to_string()), "{:?}", app.args);
        assert_eq!(app.args.last().map(String::as_str), Some("demo.App"), "{:?}", app.args);
    }

    #[test]
    fn debug_configs_use_jar_for_host_debugger_instead_of_argfile() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "build.read"]);
        mock.add_project("/project");
        mock.add_file(".echo-agent/deps.cp", "/deps/a.jar:/deps/b.jar");
        mock.add_file("app/src/main/java/demo/YudaoApplication.java", "package demo; @SpringBootApplication public class YudaoApplication {}");
        mock.add_file("app/target/app.jar", "jar");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.java_args = vec!["-jar".into(), "app/target/app.jar".into()];
        let p = mock.invocation().project().unwrap();
        let key = exploded::fingerprint(&p, "/project", &c);
        exploded::write_meta(&p, &exploded::Meta { key, main_class: "demo.YudaoApplication".into() }).unwrap();
        let entries = configs("/project", &c, &["-javaagent:/project/echo-agent.jar".to_string()]).unwrap();
        let app = entries.iter().find(|e| e.id == "app").unwrap();
        assert!(app.args.contains(&"-javaagent:/project/echo-agent.jar".to_string()), "{:?}", app.args);
        assert!(app.args.windows(2).any(|w| w == ["-jar", "app/target/app.jar"]), "debug 引擎必须走 -jar 以便宿主调试器识别: {:?}", app.args);
        assert!(!app.args.iter().any(|a| a.starts_with('@')), "debug 引擎不应传 @argfile 给宿主调试器: {:?}", app.args);
    }

    fn persist_auto(mock: &MockHost, value: &serde_json::Value) {
        let _ = mock;
        let key = format!("auto:{}", project_key("/project"));
        let mut base: serde_json::Value = host::storage::get(&key).unwrap()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_else(|| serde_json::json!({"enabled": true, "manual_override": null, "fingerprints": {}}));
        for (name, field) in value.as_object().unwrap() {
            base[name] = field.clone();
        }
        host::storage::set(&key, &base.to_string()).unwrap();
    }

    #[test]
    fn render_two_independent_projects_to_target_ui_check_without_cross_state() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        let a = "/work/alpha/demo";
        let b = "/work/beta/demo";
        mock.add_project(a);
        mock.add_project(b);
        let mut ca = config();
        ca.engine = "debug".into();
        ca.launch = "java".into();
        ca.pom = "pom.xml".into();
        let mut cb = config();
        cb.engine = "echo".into();
        cb.launch = "java".into();
        cb.pom = "pom.xml".into();
        save(a, &ca).unwrap();
        save(b, &cb).unwrap();
        host::storage::set(&format!("auto:{}", project_key(a)), &serde_json::json!({
            "enabled": true,
            "manual_override": true,
            "app_running": "app-alpha",
            "tracked_by": auto::current_instance_id(),
            "last_compile_ok": true,
            "last_compile_at": 1_700_000_000_000u64,
            "last_compile_ms": 2345
        }).to_string()).unwrap();
        host::storage::set(&format!("auto:{}", project_key(b)), &serde_json::json!({
            "enabled": false,
            "manual_override": false,
            "last_compile_ok": false
        }).to_string()).unwrap();

        mock.set_project_root(Some(a));
        let view = Integration.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html_a) = view.body else { panic!("console must render html") };
        assert!(html_a.contains("运行中") && html_a.contains("2.3s"), "A 面板应显示 A 的运行与编译状态");
        context_is(&mock, "run-state", ContextValue::Text("running".into()));
        std::fs::create_dir_all("target/ui-check").unwrap();
        std::fs::write("target/ui-check/panel-project-a-0.8.7.html", &html_a).unwrap();

        mock.set_project_root(Some(b));
        let view = Integration.render("modules", None, &mock.invocation()).unwrap();
        let Body::Html(html_b) = view.body else { panic!("console must render html") };
        assert!(html_b.contains("已暂停") && html_b.contains("编译失败"), "B 面板应显示 B 的暂停与失败状态");
        assert!(!html_b.contains("运行中") && !html_b.contains("2.3s"), "B 面板不能混入 A 的运行/编译状态: {html_b}");
        context_is(&mock, "run-state", ContextValue::Text("idle".into()));
        context_is(&mock, "auto-enabled", ContextValue::Flag(false));
        std::fs::write("target/ui-check/panel-project-b-0.8.7.html", &html_b).unwrap();
        assert_ne!(html_a, html_b);
    }

    #[test]
    fn panel_distinguishes_partial_full_and_restart_required_agent_states() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        mock.add_project("/project");
        let mut c = config();
        c.engine = "echo".into();
        c.launch = "java".into();
        save("/project", &c).unwrap();
        let invocation = mock.invocation();
        let p = invocation.project().unwrap();
        let status = |state: &str, pending: u32, restart: bool, failures: serde_json::Value| {
            serde_json::json!({
                "engine": "echo", "mode": "reload", "session": "agent-uuid-7", "pid": "42",
                "state": state, "updated_at": 1_700_000_000_000u64, "last_reload_at": 1_700_000_000_000u64,
                "reload_count": 3, "pending_failures": pending, "pending_restart": restart,
                "failures": failures, "class": "Demo", "message": "msg",
                "request_target": "", "request_seq": 0
            }).to_string()
        };
        // 全部成功。
        p.write_file(".echo-agent/status.json", &status("reloaded", 0, false, serde_json::json!({}))).unwrap();
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("全部成功：类已热更新"), "{html}");
        assert!(!html.contains("部分成功"), "{html}");
        // 同批好坏类/仍有未解决失败：只能显示部分成功，不能冒充全部成功。
        p.write_file(".echo-agent/status.json", &status("partial_reload", 1, true, serde_json::json!({"Bad": "Restart required: schema changed"}))).unwrap();
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("部分成功：部分类已热更新，其余需修复或重启"), "{html}");
        assert!(!html.contains("全部成功"), "{html}");
        assert!(!html.contains("Agent 最近状态正常"), "{html}");
        // 旧版状态文件仍为 reloaded 但带 pending_restart/pending_failures，同样按部分成功处理，杜绝过期成功提示。
        p.write_file(".echo-agent/status.json", &status("reloaded", 1, false, serde_json::json!({"Bad": "boom"}))).unwrap();
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("部分成功"), "{html}");
        assert!(!html.contains("全部成功") && !html.contains("Agent 最近状态正常"), "{html}");
        // 结构变更未应用：提示需要重启服务。
        p.write_file(".echo-agent/status.json", &status("restart_required", 1, true, serde_json::json!({"Bad": "Restart required: schema changed"}))).unwrap();
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("需要重启服务：结构变更不支持热更新"), "{html}");
        assert!(!html.contains("全部成功") && !html.contains("部分成功"), "{html}");
        // 视图详情同时包含未应用失败原因。
        let detail = echo::status(&p).unwrap();
        assert!(detail.contains("需要重启服务") && detail.contains("Bad：Restart required: schema changed"), "{detail}");
    }

    fn debug_engine_fixture() -> (MockHost, Config) {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage", "events", "editor.read"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><artifactId>root</artifactId><version>1</version></project>");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId><version>1</version></project>");
        mock.set_setting("echoAgentJar", "\"C:/Old/echo-agent-0.7.0.jar\"");
        let mut c = config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.java_args = vec!["-jar".into(), "app/target/app-old.jar".into()];
        c.profile_mode = Some("manual".into());
        c.profile = "dev".into();
        c.jvm_args = vec!["-Xmx256m".into()];
        save("/project", &c).unwrap();
        (mock, c)
    }

    #[test]
    fn app_unknown_exit_hides_stale_green_and_old_mapper_feedback_and_recovers_on_retry() {
        let (mock, c) = debug_engine_fixture();
        assert_eq!(c.engine, "debug");
        let invocation = mock.invocation();
        let p = invocation.project().unwrap();
        p.write_file(".echo-agent/status.json", &serde_json::json!({
            "engine": "echo", "mode": "refresh-only", "session": "old-agent", "pid": "1234",
            "state": "refreshed", "updated_at": 1_700_000_000_000u64, "last_reload_at": 0,
            "reload_count": 1, "pending_failures": 0, "pending_restart": false, "failures": {},
            "class": "spring", "message": "Spring refreshed; MyBatis XML: 1 reloaded",
            "request_target": "old-agent", "request_seq": 7
        }).to_string()).unwrap();
        host::storage::set(&scoped_key("redefined:project:", "/project"), &serde_json::json!({
            "session": "dbg-old", "config": "app", "classes": [], "error": null, "at": 1,
            "request": {
                "seq": 7, "note": "已写入自动 Mapper 刷新请求，等待 Agent 回执",
                "target": "old-agent", "at": 1, "kind": "auto-mapper", "change_seq": 1
            },
            "history": [],
            "not_refreshed": null
        }).to_string()).unwrap();

        let started = openidea_plugin::Event::Other { kind: "run-started".into(), data: r#"{"id":"app-1","config":"app","debug":true}"#.into() };
        let exited = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"app-1","config":"app","status":null,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[started, exited], &invocation);

        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"status fail\"") && html.contains("启动失败"), "{html}");
        assert!(html.contains("退出码未知") && html.contains("Debug 控制台"), "{html}");
        assert!(!html.contains("Agent 最近状态正常"), "异常退出后必须隐藏旧绿色 Agent 状态: {html}");
        assert!(!html.contains("Mapper XML 已重载") && !html.contains("MyBatis XML: 1 reloaded"), "异常退出后必须隐藏旧 Mapper 回执: {html}");
        assert!(ui_message_banner("/project").contains("启动失败") && ui_message_banner("/project").contains("Debug 控制台"));
        assert!(mock.stopped_runs().is_empty(), "异常退出不得自动停服或重启");

        // 可重试；后续成功启动恢复为运行中，不再残留启动失败。
        persist_auto(&mock, &serde_json::json!({"app_running": null, "pending_run": null, "last_run_ok": false}));
        let retried = openidea_plugin::Event::Other { kind: "run-started".into(), data: r#"{"id":"app-2","config":"app","debug":true}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[retried], &invocation);
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("class=\"status ok\"") && html.contains("运行中") && !html.contains("启动失败"), "{html}");
        assert!(mock.stopped_runs().is_empty(), "恢复过程不得停止任何服务");
        assert_eq!(load("/project").unwrap().unwrap().engine, "debug");
    }

    #[test]
    fn app_actual_nonzero_exit_reports_code_not_unknown() {
        let (mock, _) = debug_engine_fixture();
        let invocation = mock.invocation();
        let started = openidea_plugin::Event::Other { kind: "run-started".into(), data: r#"{"id":"app-1","config":"app","debug":true}"#.into() };
        let exited = openidea_plugin::Event::Other { kind: "run-exited".into(), data: r#"{"id":"app-1","config":"app","status":2,"killed":false}"#.into() };
        <Integration as Plugin>::handle_events(&mut Integration, &[started, exited], &invocation);
        let view = Integration.render("modules", None, &invocation).unwrap();
        let Body::Html(html) = view.body else { panic!("console must render html") };
        assert!(html.contains("启动失败") && html.contains("退出码 2") && html.contains("Debug 控制台"), "{html}");
        assert!(!html.contains("退出码未知"), "{html}");
        assert!(ui_message_banner("/project").contains("退出码 2"));
    }

    #[test]
    fn engine_select_switches_builtin_echo_and_debug_preserving_exploded_profile_cache_and_agent() {
        let (mock, c) = debug_engine_fixture();
        let invocation = mock.invocation();
        let p = invocation.project().unwrap();
        let key = exploded::fingerprint(&p, "/project", &c);
        p.write_file(".echo-agent/deps.meta.json", &serde_json::json!({"key": key, "main_class": "demo.App"}).to_string()).unwrap();
        p.write_file(".echo-agent/deps.cp", "/deps/a.jar").unwrap();
        assert!(matches!(launch_mode(&p, "/project", &c).unwrap(), LaunchMode::ManagedJar));

        mock.answer_next_prompt(Some(&["echo"]));
        let message = Integration.run_command("engine-select", &invocation, None).unwrap().unwrap();
        assert!(message.contains("已切换到内置 Echo 热更新") && message.contains("完全重载 Echo Hot Reload 插件") && message.contains("重启 OpenIDEA"), "{message}");
        assert!(message.contains("无断点") && message.contains("mode=reload"), "{message}");
        let stored = load("/project").unwrap().unwrap();
        assert_eq!(stored.engine, "echo");
        assert_eq!(stored.profile, "dev");
        assert_eq!(stored.profile_mode.as_deref(), Some("manual"));
        assert_eq!(stored.launch, "java");
        assert_eq!(stored.java_args, c.java_args);
        assert_eq!(stored.jvm_args, c.jvm_args);
        let properties = p.read_file(".echo-agent/agent.properties").unwrap();
        assert!(properties.contains("mode=reload") && properties.contains("root.0=/project/app/target/classes"), "{properties}");
        let agent = global_agent("/project", &stored).unwrap();
        assert!(agent[0].contains(&format!("echo-agent-{}.jar", env!("CARGO_PKG_VERSION"))), "切到内置 Echo 必须使用内嵌 Agent: {agent:?}");
        assert!(!agent[0].contains("echo-agent-0.7.0.jar"), "{agent:?}");
        // 切换引擎复用同一份 deps 缓存，继续使用 Exploded @argfile，不回落旧 JAR。
        assert!(matches!(launch_mode(&p, "/project", &stored).unwrap(), LaunchMode::Exploded { .. }));
        let entries = configs("/project", &stored, &agent).unwrap();
        let app = entries.iter().find(|e| e.id == "app").unwrap();
        assert_eq!(app.program, "java");
        assert!(app.args.iter().any(|a| a.starts_with('@') && a.ends_with("classpath.argfile")), "{:?}", app.args);
        assert!(app.args.iter().any(|a| a == "demo.App"), "{:?}", app.args);
        assert!(app.args.iter().any(|a| a.starts_with("-javaagent:")), "{:?}", app.args);
        assert!(!app.args.iter().any(|a| a == "-jar" || a.to_ascii_lowercase().contains("jdwp")), "{:?}", app.args);
        let cp_argfile = p.read_file(exploded::CLASSPATH_ARGFILE).unwrap();
        assert!(cp_argfile.contains("-Dspring.profiles.active=dev"), "{cp_argfile}");
        assert!(cp_argfile.contains("-XX:TieredStopAtLevel=1"), "{cp_argfile}");
        assert!(cp_argfile.contains("/project/app/target/classes") && cp_argfile.contains("/deps/a.jar"), "{cp_argfile}");
        let argfile = p.read_file(exploded::ARGFILE).unwrap();
        assert!(argfile.contains("/project/app/target/classes") && argfile.contains("/deps/a.jar") && argfile.contains("demo.App"), "{argfile}");
        assert!(argfile.contains("-Dspring.profiles.active=dev") && argfile.contains("-javaagent:"), "{argfile}");
        assert!(!argfile.contains("-jar") && !argfile.to_ascii_lowercase().contains("jdwp"), "{argfile}");
        let executions = Integration.execution_configurations("/project");
        let app_exec = executions.iter().find(|e| e.launch.config.id == "app").unwrap();
        assert!(app_exec.launch.debugger.is_none(), "内置 Echo 必须普通 Java 启动（debug=false，无调试器）");
        assert_eq!(app_exec.launch.config.program, "java");
        assert!(app_exec.launch.config.args.iter().any(|a| a.starts_with('@') && a.ends_with("classpath.argfile")));
        assert!(app_exec.launch.config.args.iter().any(|a| a == "demo.App"));

        // 运行中禁止切换，不停止服务也不改配置。
        persist_auto(&mock, &serde_json::json!({"app_running": "live-app"}));
        mock.answer_next_prompt(Some(&["debug"]));
        let err = Integration.run_command("engine-select", &invocation, None).unwrap_err().to_string();
        assert!(err.contains("运行中") && err.contains("停止服务"), "{err}");
        assert_eq!(load("/project").unwrap().unwrap().engine, "echo");
        assert!(mock.stopped_runs().is_empty(), "禁止切换入口不得停止服务");

        // 停止后可切回 Debug，保留配置并恢复显式 Java 调试。
        persist_auto(&mock, &serde_json::json!({"app_running": null}));
        mock.answer_next_prompt(Some(&["debug"]));
        let back = Integration.run_command("engine-select", &invocation, None).unwrap().unwrap();
        assert!(back.contains("已切换到 Debug 宿主热更新") && back.contains("完全重载 Echo Hot Reload 插件"), "{back}");
        let debug = load("/project").unwrap().unwrap();
        assert_eq!(debug.engine, "debug");
        assert_eq!(debug.profile, "dev");
        assert_eq!(debug.java_args, c.java_args);
        let debug_properties = p.read_file(".echo-agent/agent.properties").unwrap();
        assert!(debug_properties.contains("mode=refresh-only"), "{debug_properties}");
        let debug_exec = Integration.execution_configurations("/project").into_iter().find(|e| e.launch.config.id == "app").unwrap();
        assert!(matches!(debug_exec.launch.debugger, Some(openidea_plugin::Debugger::Launch { .. })), "切回 Debug 必须保留显式 Java 调试器");
        assert!(debug_exec.launch.config.args.iter().all(|a| !a.to_ascii_lowercase().contains("jdwp")));
        assert!(mock.stopped_runs().is_empty());
    }
}
