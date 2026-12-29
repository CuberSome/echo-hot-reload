//! Echo Agent integration. No JRebel library or rebel.xml required.
use super::*;

pub(super) const CONFIG_FILE: &str = ".echo-agent/agent.properties";
const STATUS_FILE: &str = ".echo-agent/status.json";
/// 构建时随 wasm 内嵌的 Echo Agent 字节，避免从项目或旧插件目录误选不明/旧版 JAR。
const EMBEDDED_AGENT: &[u8] = include_bytes!("../dist/echo-agent.jar");
const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

fn normalized(path: &str) -> String {
    path.trim().replace('\\', "/")
}

fn validate_jar(jar: &str) -> Result<String, Error> {
    let absolute = jar.starts_with('/') || (jar.as_bytes().get(1) == Some(&b':') && jar.as_bytes().get(2) == Some(&b'/'));
    if !absolute || !jar.ends_with(".jar") || jar.contains(['"', '=']) || jar.chars().any(char::is_control) {
        return Err(format!("Echo Agent JAR 路径无效。请打开 Settings > Plugins > Echo Hot Reload 填写 echoAgentJar 的绝对路径（新版示例：C:/Echo/echo-agent-{AGENT_VERSION}.jar）。").into());
    }
    Ok(jar.to_owned())
}

fn existing_file(path: &str) -> bool {
    matches!(host::fs::stat(path), Ok(stat) if matches!(stat.kind, openidea_plugin::FileKind::File))
}

fn parse_agent_jar_version(name: &str) -> Option<(u64, u64, u64)> {
    let rest = name.strip_prefix("echo-agent-")?.strip_suffix(".jar")?;
    let mut parts = rest.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() { return None; }
    Some((major, minor, patch))
}

/// 统计插件数据目录中多余的历史 `echo-agent-*.jar`（SDK 暂不提供删除文件接口，仅做诊断提示）。
pub(super) fn old_agent_jars_count() -> usize {
    let Ok(dir) = host::fs::plugin_dir() else { return 0; };
    let Ok(entries) = host::fs::read_dir(&normalized(&dir)) else { return 0; };
    let current_name = format!("echo-agent-{AGENT_VERSION}.jar");
    entries
        .into_iter()
        .filter(|entry| {
            !entry.name.eq_ignore_ascii_case(&current_name)
                && parse_agent_jar_version(&entry.name).is_some()
        })
        .count()
}

/// 按版本把内嵌 Agent 释放到插件私有数据目录；只认可当前版本文件名，
/// 不扫描项目 `.echo-agent`，也不回落到旧的无版本 `echo-agent.jar`。
pub(super) fn release_embedded_jar() -> Result<String, Error> {
    let dir = normalized(&host::fs::plugin_dir()?);
    let path = join(&dir, &format!("echo-agent-{AGENT_VERSION}.jar"));
    let up_to_date = matches!(host::fs::read_bytes(&path), Ok(bytes) if bytes == EMBEDDED_AGENT);
    if !up_to_date {
        host::fs::write_bytes(&path, EMBEDDED_AGENT).map_err(|e| {
            format!(
                "无法释放内置 Echo Agent {AGENT_VERSION} 到插件数据目录 {path}：{e}。请打开 Settings > Plugins > Echo Hot Reload，在 echoAgentJar 填写新版 echo-agent-{AGENT_VERSION}.jar 的绝对路径（不要选旧 jar）。"
            )
        })?;
    }
    if !existing_file(&path) {
        return Err(format!("内置 Echo Agent {AGENT_VERSION} 释放后不存在：{path}。请在 echoAgentJar 填写新版 echo-agent-{AGENT_VERSION}.jar 的绝对路径。").into());
    }
    validate_jar(&path)
}

const BUILTIN_PREFIX: &str = "echo-builtin:project:";

/// 当前项目是否已选择优先使用内置 Agent（只影响该项目，不改全局手选路径）。
pub(super) fn prefers_builtin(root: &str) -> bool {
    let Ok(Some(raw)) = scoped_get(BUILTIN_PREFIX, root) else { return false; };
    serde_json::from_str::<serde_json::Value>(&raw).ok()
        .and_then(|v| v.get("prefer_builtin").and_then(|b| b.as_bool()))
        .unwrap_or(false)
}

/// 原手选路径只用于面板折叠详情，不进入主提示文案。
pub(super) fn manual_jar_path() -> String {
    normalized(&host::setting_string("echoAgentJar").unwrap_or_default())
}

/// 为当前项目持久化“优先内置 Agent”选项：保留原 echoAgentJar 设置不动。
/// 先确认内置 Agent 可释放并校验通过，写入失败时返回错误，不假报成功。
pub(super) fn use_builtin(root: &str) -> Result<String, Error> {
    let jar = release_embedded_jar()?;
    let manual = manual_jar_path();
    let value = serde_json::json!({ "prefer_builtin": true, "manual": manual }).to_string();
    scoped_set(BUILTIN_PREFIX, root, &value)
        .map_err(|e| format!("使用内置 Agent 失败：无法保存当前项目选项（{e}），原设置未修改。"))?;
    if let Err(e) = validate_jar(&jar) {
        let _ = scoped_delete(BUILTIN_PREFIX, root);
        return Err(e);
    }
    Ok("已选内置 Agent · 请重载插件并重启服务".into())
}

/// 移除当前项目的内置 Agent 优先选项，恢复原手选路径（原设置从未被改写）。
pub(super) fn restore_manual(root: &str) -> Result<String, Error> {
    scoped_delete(BUILTIN_PREFIX, root)
        .map_err(|e| format!("恢复原 Agent 设置失败：{e}"))?;
    Ok("已恢复原设置 · 请重载插件并重启服务".into())
}

/// 本项目优先内置时忽略手选路径；未设置时手选设置始终优先，只有留空才用内嵌 Agent。
pub(super) fn agent_jar(root: &str) -> Result<String, Error> {
    if prefers_builtin(root) { return release_embedded_jar(); }
    let configured = normalized(&host::setting_string("echoAgentJar").unwrap_or_default());
    if !configured.is_empty() { return validate_jar(&configured); }
    release_embedded_jar()
}

fn file_uri(path: &str) -> String {
    let path = path.replace('\\', "/");
    let mut encoded = String::from(if path.starts_with('/') { "file://" } else { "file:///" });
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~:".contains(&b) { encoded.push(b as char); }
        else { encoded.push_str(&format!("%{b:02X}")); }
    }
    encoded
}

pub(super) fn agent_arg(root: &str) -> Result<String, Error> {
    let jar = agent_jar(root)?;
    Ok(format!("-javaagent:{jar}={}", file_uri(&join(root, CONFIG_FILE))))
}

pub(super) fn generate(p: &Project, c: &Config) -> Result<(), Error> {
    // debug 引擎只让 Agent 做 Spring 刷新；类重定义由宿主 java-debug 完成。
    if c.engine == "debug" {
        return write_backed_up(p, CONFIG_FILE, "# Echo Agent refresh-only: do not redefine classes; refresh Spring on host java-classes-redefined.\nmode=refresh-only\n");
    }
    let root = p.root()?.replace('\\', "/");
    let mut roots = std::collections::BTreeSet::new();
    for module in c.modules.iter().filter(|m| m.enabled) {
        for output in &module.classes { roots.insert(join(&join(&root, &relative(&module.path)?), &relative(output)?)); }
    }
    // 自动收敛：若存在 runtime.argfile，仅保留当前启动服务实际依赖的本地 target/classes 目录
    if let Ok(argfile) = p.read_file(".echo-agent/runtime.argfile") {
        let mut active = std::collections::BTreeSet::new();
        for line in argfile.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("-cp ") {
                let cp = rest.trim_matches('"');
                for entry in cp.split(';') {
                    let norm = entry.trim().replace('\\', "/");
                    if norm.ends_with("/target/classes") && !norm.contains("/.m2/") {
                        active.insert(norm.to_ascii_lowercase());
                    }
                }
            }
        }
        if !active.is_empty() {
            let scoped: std::collections::BTreeSet<String> = roots.iter()
                .filter(|dir| active.contains(&dir.replace('\\', "/").to_ascii_lowercase()))
                .cloned()
                .collect();
            if !scoped.is_empty() {
                roots = scoped;
            }
        }
    }
    let mut content = String::from("# Echo Agent: ordinary Java reload mode; UTF-8 class output directories; restart service after changing mappings.\nmode=reload\n");
    for (i, dir) in roots.iter().enumerate() {
        // Properties.load treats backslash as escape, hence normalized forward slashes.
        content.push_str(&format!("root.{i}={dir}\n"));
    }
    write_backed_up(p, CONFIG_FILE, &content)
}

pub(super) fn status(p: &Project) -> Result<String, Error> {
    if !p.exists(STATUS_FILE)? { return Ok("尚无 Echo Agent 重载记录，请使用 Echo Hot Reload: Run Application 启动服务。".into()); }
    let value: serde_json::Value = serde_json::from_str(&p.read_file(STATUS_FILE)?).map_err(|e| format!("重载记录读取失败：{e}"))?;
    let s = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or("未知").to_owned();
    let raw_state = s("state");
    let pending_restart = value["pending_restart"].as_bool().unwrap_or(false);
    let pending_failures = value["pending_failures"].as_u64().unwrap_or(0);
    let partial = raw_state == "partial_reload" || (raw_state == "reloaded" && (pending_restart || pending_failures > 0));
    let state = if partial {
        if pending_restart { "部分成功：部分类已热更新，仍有类需要重启服务" } else { "部分成功：部分类已热更新，仍有类未应用" }
    } else {
        match raw_state.as_str() {
            "ready" => "已启动，等待类变更", "reloaded" => "类重载成功（全部成功）", "restart_required" => "需要重启服务（结构变更不支持热更新）",
            "reload_failed" => "类重载失败", "stopped" => "服务已停止", "not_loaded" => "类尚未加载",
            "refreshed" => "Spring 已刷新", "refresh_skipped" => "无需刷新（未发现可刷新 Bean）", "refresh_failed" => "Spring 刷新失败", _ => "Agent 错误",
        }
    };
    let failures = value["failures"].as_object().map(|map| map.iter()
        .map(|(name, reason)| format!("{name}：{}", reason.as_str().unwrap_or("")))
        .collect::<Vec<_>>().join("\n")).unwrap_or_default();
    Ok(format!("{state}\n记录的 JVM PID：{}\n类：{}\n成功重载次数：{}\n上次重载：{}\n记录更新：{}\n{}\n尚未应用的变更：{}\n{}\n{}这是 Agent 写入的记录，不代表 PID 目前仍在运行。", s("pid"), s("class"), value["reload_count"],
        auto::compile_time_text(value["last_reload_at"].as_u64().filter(|v| *v > 0)),
        auto::compile_time_text(value["updated_at"].as_u64()), s("message"), pending_failures, value["failures"],
        if failures.is_empty() { String::new() } else { format!("未应用变更详情：\n{failures}\n") }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    #[test]
    fn echo_launch_needs_no_jrebel_and_does_not_write_rebel_xml() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_setting("echoAgentJar", "\"C:/Echo Agent/echo-agent.jar\"");
        let p = mock.invocation().project().unwrap();
        let mut c = crate::tests::config(); c.engine = "echo".into();
        generate(&p, &c).unwrap();
        assert!(p.read_file(CONFIG_FILE).unwrap().contains("root.0=/project/app/target/classes"));
        assert!(!p.exists("app/src/main/resources/rebel.xml").unwrap());
        let arg = global_agent("C:/项目 space", &c).unwrap();
        assert!(arg[0].contains("file:///C:/%E9%A1%B9%E7%9B%AE%20space/"));
        let configs = configs("C:/项目 space", &c, &arg).unwrap();
        assert!(configs[0].args.iter().any(|a| a.contains("-javaagent:")));
        assert!(!configs[0].args.iter().any(|a| a.contains("-agentpath:")));
    }

    #[test]
    fn old_config_keeps_jrebel_engine() {
        let mut value = serde_json::to_value(crate::tests::config()).unwrap();
        value.as_object_mut().unwrap().remove("engine");
        let old: Config = serde_json::from_value(value).unwrap();
        assert_eq!(old.engine, "jrebel");
    }

    #[test]
    fn agent_jar_releases_versioned_embedded_jar_and_never_overrides_manual_setting() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        // 插件数据目录里遗留的旧无版本 JAR 与项目自带 JAR 都不能被自动选中。
        mock.add_external_file("/openidea/plugin-data/mock/files/echo-agent.jar", "old jar");
        mock.add_external_file("/project/.echo-agent/echo-agent.jar", "project jar");
        let expected = format!("/openidea/plugin-data/mock/files/echo-agent-{AGENT_VERSION}.jar");
        assert_eq!(agent_jar("").unwrap(), expected);
        assert_eq!(host::fs::read_bytes(&expected).unwrap(), EMBEDDED_AGENT);
        // 重复调用不重写且结果稳定。
        assert_eq!(agent_jar("").unwrap(), expected);
        assert_eq!(host::fs::read_bytes(&expected).unwrap(), EMBEDDED_AGENT);
        // 手选值优先，即使手选无效也不会悄悄回退到自动发现。
        mock.set_setting("echoAgentJar", "\"relative/bad.jar\"");
        assert!(agent_jar("").unwrap_err().to_string().contains("echoAgentJar"));
        mock.set_setting("echoAgentJar", "\"C:/Manual/echo-agent.jar\"");
        assert_eq!(agent_jar("").unwrap(), "C:/Manual/echo-agent.jar");
    }

    #[test]
    fn embedded_agent_rewrites_tampered_versioned_file() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        let path = format!("/openidea/plugin-data/mock/files/echo-agent-{AGENT_VERSION}.jar");
        mock.add_external_file(&path, "tampered");
        assert_eq!(agent_jar("").unwrap(), path);
        assert_eq!(host::fs::read_bytes(&path).unwrap(), EMBEDDED_AGENT);
    }

    #[test]
    fn builtin_preference_is_per_project_restorable_and_failure_is_not_success() {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.set_setting("echoAgentJar", "\"C:/Old/echo-agent-0.7.0.jar\"");
        let embedded = format!("/openidea/plugin-data/mock/files/echo-agent-{AGENT_VERSION}.jar");
        assert_eq!(agent_jar("/project").unwrap(), "C:/Old/echo-agent-0.7.0.jar");
        let message = use_builtin("/project").unwrap();
        assert_eq!(message, "已选内置 Agent · 请重载插件并重启服务");
        assert!(!message.contains("C:/Old/echo-agent-0.7.0.jar"), "{message}");
        // 只影响当前项目，手选设置原样保留。
        assert_eq!(host::setting_string("echoAgentJar").unwrap(), "C:/Old/echo-agent-0.7.0.jar");
        assert_eq!(agent_jar("/project").unwrap(), embedded);
        assert_eq!(agent_jar("/other").unwrap(), "C:/Old/echo-agent-0.7.0.jar");
        let restore = restore_manual("/project").unwrap();
        assert_eq!(restore, "已恢复原设置 · 请重载插件并重启服务");
        assert!(!restore.contains("C:/Old/echo-agent-0.7.0.jar"), "{restore}");
        assert_eq!(manual_jar_path(), "C:/Old/echo-agent-0.7.0.jar");
        assert!(!prefers_builtin("/project"));
        assert_eq!(agent_jar("/project").unwrap(), "C:/Old/echo-agent-0.7.0.jar");

        // 缺少 storage 权限时持久化失败，不能假报成功。
        let denied = MockHost::install().with_capabilities(&["project.read"]);
        denied.set_setting("echoAgentJar", "\"C:/Old/echo-agent-0.7.0.jar\"");
        let err = use_builtin("/project").unwrap_err().to_string();
        assert!(err.contains("使用内置 Agent 失败"), "{err}");
        assert_eq!(host::setting_string("echoAgentJar").unwrap(), "C:/Old/echo-agent-0.7.0.jar");
        assert_eq!(agent_jar("/project").unwrap(), "C:/Old/echo-agent-0.7.0.jar");
    }
}
