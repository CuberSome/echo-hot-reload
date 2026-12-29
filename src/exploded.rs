//! Exploded Classpath（`-cp @argfile`）与启动缓存辅助。
//!
//! 以启动模块（`pom` 所在模块）的 Maven runtime 传递依赖为准生成 `@argfile`；
//! 本地模块 class 目录替换同名 artifact，未参与启动依赖链的模块不进入 classpath。
//! 依赖缓存按启动模块/POM 链/profile/JDK/配置指纹失效；普通 Java 修改不改变指纹。
use super::*;
use std::collections::BTreeSet;

/// 生成的 Java 9+ `@argfile` 相对项目根的路径。
pub(super) const ARGFILE: &str = ".echo-agent/runtime.argfile";
pub(super) const CLASSPATH_ARGFILE: &str = ".echo-agent/classpath.argfile";
/// 依赖 classpath 缓存文件相对项目根的路径。
pub(super) const DEPS_FILE: &str = ".echo-agent/deps.cp";
/// 依赖缓存元信息（指纹与主类）。
pub(super) const META_FILE: &str = ".echo-agent/deps.meta.json";
/// 后台 Maven 依赖任务临时输出（相对各模块 basedir）。
pub(super) const DEPS_TEMP_REL: &str = "target/echo-deps.cp";
/// 后台 javac 使用的稳定 argfile。
pub(super) const JAVAC_FILE: &str = ".echo-agent/javac.argfile";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Meta {
    pub(super) key: String,
    #[serde(default)]
    pub(super) main_class: String,
}

pub(super) fn normalize_abs(path: &str) -> String {
    let mut s = path.trim().replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        if s.len() == 3 && s.as_bytes()[1] == b':' { break; }
        s.pop();
    }
    if s.is_empty() { "/".to_owned() } else { s }
}

pub(super) fn looks_windows(root: &str) -> bool {
    let b = root.as_bytes();
    root.contains('\\') || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
}

fn strip_xml_blocks(text: &str, tags: &[&str]) -> String {
    let mut out = text.to_owned();
    for tag in tags {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        loop {
            let Some(start) = out.find(&open) else { break; };
            let Some(end_rel) = out[start..].find(&close) else { break; };
            let end = start + end_rel + close.len();
            out.replace_range(start..end, "");
        }
    }
    out
}

fn parent_pom_rel(text: &str, current_pom: &str) -> Option<String> {
    let parent_block = {
        let start = text.find("<parent>")?;
        let end_rel = text[start..].find("</parent>")?;
        &text[start..start + end_rel + "</parent>".len()]
    };
    let raw = xml_tag_text(parent_block, "relativePath").unwrap_or_default();
    let rel = raw.trim().replace('\\', "/");
    let dir = current_pom.trim_end_matches('/').rsplit_once('/').map(|(d, _)| d.to_owned()).unwrap_or_default();
    let joined = if rel.is_empty() {
        if dir.is_empty() { "../pom.xml".to_owned() } else { join(&format!("{dir}/.."), "pom.xml") }
    } else if rel == ".." {
        if dir.is_empty() { "../pom.xml".to_owned() } else { join(&format!("{dir}/.."), "pom.xml") }
    } else if rel.ends_with(".xml") {
        if dir.is_empty() { rel } else { join(&dir, &rel) }
    } else {
        if dir.is_empty() { join(&rel, "pom.xml") } else { join(&dir, &join(&rel, "pom.xml")) }
    };
    let mut parts: Vec<&str> = Vec::new();
    let normalized = joined.replace('\\', "/");
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => { parts.pop()?; }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn pom_chain_hash(p: &Project, c: &Config) -> String {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = Vec::new();
    let startup = c.pom.trim().replace('\\', "/");
    if !startup.is_empty() { queue.push(startup.clone()); }
    if !queue.iter().any(|x| x == "pom.xml") { queue.push("pom.xml".into()); }
    for m in c.modules.iter().filter(|m| m.enabled || m.path == startup_module(c).as_deref().unwrap_or("")) {
        let rel = relative(&m.path).unwrap_or_default();
        let pom = if rel.is_empty() { "pom.xml".to_owned() } else { format!("{rel}/pom.xml") };
        if !queue.contains(&pom) { queue.push(pom); }
    }
    let mut parts: Vec<String> = Vec::new();
    let mut idx = 0usize;
    while idx < queue.len() && seen.len() < 64 {
        let pom = queue[idx].replace('\\', "/");
        idx += 1;
        if pom.is_empty() || !seen.insert(pom.clone()) { continue; }
        let raw = p.read_file(&pom).unwrap_or_else(|_| "<missing>".into());
        parts.push(format!("{pom}:{}", stable_hash128(&raw).0));
        if let Some(parent) = parent_pom_rel(&raw, &pom) {
            if !seen.contains(&parent) { queue.push(parent); }
        }
        for child in child_module_poms(&raw, &pom) {
            if !seen.contains(&child) && !queue.contains(&child) { queue.push(child); }
        }
    }
    parts.sort();
    let joined = parts.join("|");
    format!("{:016x}{:016x}", stable_hash128(&joined).0, stable_hash128(&joined).1)
}

fn join_rel(base_dir: &str, rel: &str) -> Option<String> {
    let base = base_dir.replace('\\', "/");
    let rel = rel.replace('\\', "/");
    let mut parts: Vec<String> = Vec::new();
    for seg in base.split('/').chain(rel.split('/')) {
        match seg {
            "" | "." => {}
            ".." => { parts.pop()?; }
            other => parts.push(other.to_owned()),
        }
    }
    Some(parts.join("/"))
}

fn xml_tag_values(text: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut values = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else { break; };
        let value = after[..end].trim();
        if !value.is_empty() { values.push(value.to_owned()); }
        rest = &after[end + close.len()..];
    }
    values
}

fn pom_dir(pom: &str) -> String {
    let pom = pom.replace('\\', "/");
    let trimmed = pom.trim_matches('/');
    if trimmed == "pom.xml" { return String::new(); }
    trimmed.strip_suffix("/pom.xml").unwrap_or_else(|| trimmed.rsplit_once('/').map(|(d, _)| d).unwrap_or("")).to_owned()
}

fn child_module_poms(raw: &str, pom: &str) -> Vec<String> {
    let text = without_xml_comments(raw);
    let dir = pom_dir(pom);
    let mut out = Vec::new();
    for module in xml_tag_values(&text, "module") {
        let Some(rel) = join_rel(&dir, module.trim()) else { continue; };
        if rel.is_empty() { continue; }
        let child = if rel.ends_with(".xml") { rel } else { format!("{rel}/pom.xml") };
        if !out.contains(&child) { out.push(child); }
    }
    out
}

/// 启动模块是否通过根 POM 的 `<modules>` 聚合链（含嵌套聚合）进入 reactor。
fn reactor_contains_module(p: &Project, target: &str) -> bool {
    let target = target.trim_matches('/').replace('\\', "/");
    if target.is_empty() { return true; }
    let mut queue = vec!["pom.xml".to_owned()];
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut idx = 0usize;
    while idx < queue.len() && seen.len() < 64 {
        let pom = queue[idx].clone();
        idx += 1;
        if !seen.insert(pom.clone()) { continue; }
        let raw = p.read_file(&pom).unwrap_or_default();
        for child in child_module_poms(&raw, &pom) {
            let dir = pom_dir(&child);
            if dir == target { return true; }
            if !seen.contains(&child) { queue.push(child); }
        }
    }
    false
}

/// 启动配置缓存指纹：启动模块/POM 依赖链/profile/JDK/相关配置。
pub(super) fn fingerprint(p: &Project, root: &str, c: &Config) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push("launch-cache-v2".into());
    // Debug 与内置 Echo 共用同一份启动模块 runtime 依赖缓存；仅切换引擎不能使 deps.cp 失效。
    let mut cache_config = c.clone();
    if matches!(cache_config.engine.as_str(), "debug" | "echo") {
        cache_config.engine = "echo".into();
    }
    parts.push(serde_json::to_string(&cache_config).unwrap_or_default());
    let selection = effective_profile(root, c);
    parts.push(format!("profile={}:{}", selection.value, selection.source.label()));
    parts.push(format!("java={}", java_program(root)));
    parts.push(format!("startup={}", startup_module(c).unwrap_or_default()));
    parts.push(format!("poms={}", pom_chain_hash(p, c)));
    let joined = parts.join("\n");
    let (a, b) = stable_hash128(&joined);
    format!("{a:016x}{b:016x}")
}

/// 启动模块相对路径（`pom` 所在目录；根 POM 返回空）。
pub(super) fn startup_module(c: &Config) -> Option<String> {
    let pom = c.pom.trim().replace('\\', "/");
    if pom.is_empty() || pom == "pom.xml" { return Some(String::new()); }
    Some(pom.strip_suffix("/pom.xml").unwrap_or("").trim_matches('/').to_owned())
}

pub(super) fn deps_temp_rel(c: &Config) -> String {
    let module = startup_module(c).unwrap_or_default();
    if module.is_empty() { DEPS_TEMP_REL.to_owned() } else { format!("{module}/{DEPS_TEMP_REL}") }
}

fn maven_profile_and_property_args(compile_args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for arg in compile_args {
        if arg.starts_with("-P") || (arg.starts_with("-D") && !arg.starts_with("-Dmdep.") && !arg.starts_with("-DincludeScope")) {
            out.push(arg.clone());
        }
    }
    out
}

/// 构造后台 Maven 依赖生成参数：启动模块及其 `-am` 依赖链，runtime 范围。
/// 输出到各模块 basedir 下的 `target/echo-deps.cp`，完成后只读取启动模块那份。
pub(super) fn deps_maven_args(p: &Project, c: &Config) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let startup = startup_module(c).unwrap_or_default();
    let root_has_startup = !startup.is_empty()
        && p.exists("pom.xml").unwrap_or(false)
        && reactor_contains_module(p, &startup);
    if root_has_startup {
        args.push("-f".into());
        args.push("pom.xml".into());
        args.push("-pl".into());
        args.push(startup.clone());
        args.push("-am".into());
    } else {
        args.push("-f".into());
        args.push(if c.pom.trim().is_empty() { "pom.xml".into() } else { c.pom.trim().replace('\\', "/") });
    }
    args.extend(maven_profile_and_property_args(&c.compile_args));
    if !args.iter().any(|a| a == "-nsu" || a == "--no-snapshot-updates") {
        args.push("-nsu".into());
    }
    args.push("compile".into());
    args.push("dependency:build-classpath".into());
    args.push(format!("-Dmdep.outputFile={DEPS_TEMP_REL}"));
    args.push("-DincludeScope=runtime".into());
    args
}

pub(super) fn read_meta(p: &Project) -> Option<Meta> {
    let text = p.read_file(META_FILE).ok()?;
    serde_json::from_str(&text).ok()
}

pub(super) fn write_meta(p: &Project, meta: &Meta) -> Result<(), Error> {
    let text = serde_json::to_string(meta).map_err(|e| e.to_string())?;
    p.write_file(META_FILE, &text)
}

/// `Some(meta)` 表示缓存文件存在、非空，且指纹与当前配置一致。
pub(super) fn cache_status(p: &Project, root: &str, c: &Config) -> Result<Option<Meta>, Error> {
    let Some(meta) = read_meta(p) else { return Ok(None); };
    if meta.key != fingerprint(p, root, c) { return Ok(None); }
    match p.exists(DEPS_FILE) {
        Ok(true) => {},
        _ => return Ok(None),
    }
    let text = p.read_file(DEPS_FILE)?;
    if text.trim().is_empty() { return Ok(None); }
    Ok(Some(meta))
}

/// 把后台依赖任务输出（启动模块 basedir 下临时文件）落到项目 `.echo-agent/deps.cp`。
pub(super) fn collect_deps_output(p: &Project, root: &str, c: &Config) -> Result<String, Error> {
    let temp = deps_temp_rel(c);
    let text = p.read_file(&temp)?;
    let cp = text.trim().to_owned();
    let _ = p.write_file(&temp, "");
    if cp.is_empty() {
        return Err("Maven 未生成启动模块 runtime 依赖（deps 文件为空）".into());
    }
    p.write_file(DEPS_FILE, &cp)?;
    let _ = root;
    Ok(cp)
}

fn remove_xml_block(text: &str, tag: &str) -> String {
    let mut out = text.to_owned();
    let open_end = format!("<{tag}>");
    let open_attr = format!("<{tag} ");
    let close = format!("</{tag}>");
    loop {
        let start = out.find(&open_end).or_else(|| out.find(&open_attr));
        let Some(start) = start else { break; };
        let Some(end_rel) = out[start..].find(&close) else { break; };
        let end = start + end_rel + close.len();
        out.replace_range(start..end, "");
    }
    out
}

#[derive(Clone, Debug, Default)]
struct Coord {
    group_id: String,
    artifact_id: String,
    version: String,
}

impl Coord {
    fn complete(&self) -> bool {
        !self.group_id.is_empty() && !self.artifact_id.is_empty() && !self.version.is_empty()
            && !self.group_id.contains("${") && !self.artifact_id.contains("${") && !self.version.contains("${")
    }
}

/// 读取模块完整 Maven 坐标（groupId/artifactId/version；仅从自身与 parent 继承，不把 dependency 坐标当模块坐标）。
fn artifact_info(p: &Project, module_rel: &str) -> Option<Coord> {
    let pom = if module_rel.is_empty() { "pom.xml".to_owned() } else { format!("{module_rel}/pom.xml") };
    let raw = p.read_file(&pom).ok()?;
    let text = without_xml_comments(&raw);
    let (parent_group, parent_version) = {
        if let Some(s) = text.find("<parent>") {
            if let Some(e) = text[s..].find("</parent>") {
                let block = &text[s..s + e + 8];
                (xml_tag_text(block, "groupId"), xml_tag_text(block, "version"))
            } else { (None, None) }
        } else { (None, None) }
    };
    let own = remove_xml_block(&text, "parent");
    let properties = xml_block(&own, "properties").unwrap_or("").to_owned();
    let own = remove_xml_block(&own, "dependencies");
    let own = remove_xml_block(&own, "dependencyManagement");
    let own = remove_xml_block(&own, "build");
    let own = remove_xml_block(&own, "profiles");
    let resolve = |value: String| -> String {
        if value.starts_with("${") && value.ends_with('}') {
            let key = &value[2..value.len() - 1];
            xml_tag_text(&properties, key).unwrap_or(value)
        } else { value }
    };
    let group_id = xml_tag_text(&own, "groupId").or(parent_group).map(resolve).unwrap_or_default();
    let artifact_id = xml_tag_text(&own, "artifactId").map(resolve).unwrap_or_default();
    let version = xml_tag_text(&own, "version").or(parent_version).map(resolve).unwrap_or_default();
    Some(Coord { group_id, artifact_id, version })
}

/// 只有 jar 路径完整匹配模块的 groupId/artifactId/version 仓库布局时才替换；未知坐标保留原始依赖。
fn jar_matches_coord(entry: &str, coord: &Coord, windows: bool) -> bool {
    if !coord.complete() { return false; }
    let entry_norm = entry.trim().replace('\\', "/");
    let file = entry_norm.rsplit('/').next().unwrap_or(&entry_norm);
    let expected_file = format!("{}-{}.jar", coord.artifact_id, coord.version);
    if windows {
        if !file.eq_ignore_ascii_case(&expected_file) { return false; }
    } else if file != expected_file {
        return false;
    }
    let suffix = format!(
        "/{}/{}/{}/{}",
        coord.group_id.replace('.', "/"), coord.artifact_id, coord.version, expected_file
    );
    if windows {
        entry_norm.to_ascii_lowercase().ends_with(&suffix.to_ascii_lowercase())
    } else {
        entry_norm.ends_with(&suffix)
    }
}

fn path_key(entry: &str, windows: bool) -> String {
    let norm = entry.trim().replace('\\', "/");
    if windows { norm.to_ascii_lowercase() } else { norm }
}

/// 构建 exploded classpath：启动模块与依赖链命中的本地模块 classes 在前，其余 runtime 依赖在后；
/// 命中本地模块 artifact 的 jar 被 classes 替换；未参与启动依赖链的启用模块不进入 classpath。
pub(super) fn build_classpath(p: &Project, root: &str, c: &Config, deps_cp: &str) -> Result<String, Error> {
    let root_norm = normalize_abs(root);
    let windows = looks_windows(&root_norm);
    let separator = if windows { ';' } else { ':' };
    let deps: Vec<String> = deps_cp.split(separator).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect();
    let startup = startup_module(c).unwrap_or_default();
    struct LocalModule {
        rel: String,
        classes: String,
        coord: Coord,
        matched: bool,
    }
    let mut locals: Vec<LocalModule> = Vec::new();
    for m in c.modules.iter().filter(|m| m.enabled) {
        let rel = relative(&m.path)?;
        let classes_rel = m.classes.first().cloned().unwrap_or_else(|| "target/classes".into());
        let classes = normalize_abs(&join(&join(&root_norm, &rel), &classes_rel));
        let coord = artifact_info(p, &rel).unwrap_or_default();
        let classes_key = path_key(&classes, windows);
        let is_startup = rel == startup;
        let artifact_hit = deps.iter().any(|entry| jar_matches_coord(entry, &coord, windows));
        let path_hit = deps.iter().any(|entry| path_key(entry, windows) == classes_key);
        locals.push(LocalModule {
            rel,
            classes,
            coord,
            matched: is_startup || artifact_hit || path_hit,
        });
    }
    // 启动模块即使未在配置模块列表里也优先加入。
    let startup_classes = if !startup.is_empty() && !locals.iter().any(|l| l.rel == startup) {
        let m = Module {
            path: startup.clone(),
            enabled: true,
            classes: vec!["target/classes".into()],
            resources: Vec::new(),
            rebel_file: String::new(),
        };
        let classes = normalize_abs(&join(&join(&root_norm, &relative(&m.path)?), "target/classes"));
        let coord = artifact_info(p, &startup).unwrap_or_default();
        locals.insert(0, LocalModule { rel: startup.clone(), classes: classes.clone(), coord, matched: true });
        Some(classes)
    } else { None };
    let _ = startup_classes;
    let mut entries: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut push_unique = |value: String| {
        if value.is_empty() { return; }
        let key = path_key(&value, windows);
        if seen.insert(key) { entries.push(value); }
    };
    let mut matched_classes: Vec<String> = Vec::new();
    for l in locals.iter().filter(|l| l.matched) {
        push_unique(l.classes.clone());
        matched_classes.push(path_key(&l.classes, windows));
    }
    for entry in &deps {
        let key = path_key(entry, windows);
        if matched_classes.iter().any(|k| *k == key) { continue; }
        let replaced = locals.iter().filter(|l| l.matched).any(|l| jar_matches_coord(entry, &l.coord, windows));
        if replaced { continue; }
        push_unique(entry.clone());
    }
    Ok(entries.join(&separator.to_string()))
}

fn argfile_quote(value: &str) -> String {
    if value.contains([' ', '\t', '"', '\'', '\\']) {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_owned()
    }
}

fn argfile_lines(args: &[String]) -> String {
    let mut out = String::new();
    for arg in args {
        out.push_str(&argfile_quote(arg));
        out.push('\n');
    }
    out
}

/// 写出稳定的 `@argfile`：JVM/Agent 参数、exploded classpath、主类与程序参数全部写入文件，
/// 运行配置只引用稳定文件路径，因此依赖缓存后台生成后首次启动立即生效。
pub(super) fn write_exploded_argfile(
    p: &Project,
    root: &str,
    c: &Config,
    agent: &[String],
    jvm: &[String],
    main_class: &str,
    app_args: &[String],
    deps_cp: &str,
) -> Result<String, Error> {
    let classpath = build_classpath(p, root, c, deps_cp)?;
    let cp_line = format!("-cp \"{}\"\n", classpath.replace('\\', "\\\\").replace('"', "\\\""));
    let mut text = String::new();
    text.push_str(&argfile_lines(agent));
    text.push_str(&argfile_lines(jvm));
    text.push_str(&cp_line);
    text.push_str(main_class);
    text.push('\n');
    text.push_str(&argfile_lines(app_args));
    let mut dynamic_cp = String::new();
    dynamic_cp.push_str(&argfile_lines(jvm));
    dynamic_cp.push_str(&cp_line);
    p.write_file(ARGFILE, &text)?;
    p.write_file(CLASSPATH_ARGFILE, &dynamic_cp)?;
    Ok(join(&normalize_abs(root), ARGFILE))
}

/// 构造串行 Maven `dependency:build-classpath` 命令参数（保留旧单测接口语义）。
#[allow(dead_code)]
pub(super) fn deps_classpath_args(pom: &str, out_file: &str) -> Vec<String> {
    let normalized = pom.trim().replace('\\', "/");
    let module = normalized.trim_end_matches("pom.xml").trim_matches('/');
    let mut args = Vec::new();
    if !module.is_empty() && module != "." {
        args.push("-pl".to_owned());
        args.push(module.to_owned());
    }
    args.push("dependency:build-classpath".to_owned());
    args.push(format!("-Dmdep.outputFile={}", out_file));
    args.push("-DincludeScope=runtime".to_owned());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn config_with_extra_module() -> Config {
        let mut c = crate::tests::config();
        let mut common = c.modules[0].clone();
        common.path = "common".into();
        c.modules.push(common);
        let mut disabled = c.modules[0].clone();
        disabled.path = "disabled".into();
        disabled.enabled = false;
        c.modules.push(disabled);
        c
    }

    #[test]
    fn exploded_classpath_uses_startup_deps_and_replaces_local_artifacts() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><groupId>com.acme</groupId><artifactId>root</artifactId><version>1.0</version></project>");
        mock.add_file("app/pom.xml", "<project><parent><groupId>com.acme</groupId><artifactId>root</artifactId><version>1.0</version></parent><artifactId>app</artifactId></project>");
        mock.add_file("common/pom.xml", "<project><parent><groupId>com.acme</groupId><artifactId>root</artifactId><version>1.0</version></parent><artifactId>common</artifactId><version>2.0</version></project>");
        mock.add_file("unrelated/pom.xml", "<project><parent><groupId>com.acme</groupId><artifactId>root</artifactId><version>1.0</version></parent><artifactId>unrelated</artifactId></project>");
        let p = mock.invocation().project().unwrap();
        let mut c = config_with_extra_module();
        let mut unrelated = c.modules[0].clone();
        unrelated.path = "unrelated".into();
        c.modules.push(unrelated);
        let cp = build_classpath(
            &p,
            "/project",
            &c,
            "/deps/a.jar:/deps/b.jar:/repo/com/acme/common/2.0/common-2.0.jar:/repo/com/other/common/2.0/common-2.0.jar:/repo/com/acme/common/3.0/common-3.0.jar:/libs/common-2.0.jar:/m2/tool-1.0.jar:/deps/a.jar",
        ).unwrap();
        assert_eq!(
            cp,
            "/project/app/target/classes:/project/common/target/classes:/deps/a.jar:/deps/b.jar:/repo/com/other/common/2.0/common-2.0.jar:/repo/com/acme/common/3.0/common-3.0.jar:/libs/common-2.0.jar:/m2/tool-1.0.jar"
        );
        assert!(!cp.contains("unrelated"), "{cp}");
        assert!(!cp.contains("/repo/com/acme/common/2.0/common-2.0.jar"), "本地模块 artifact jar 必须被 classes 替换: {cp}");
        assert!(cp.contains("/repo/com/other/common/2.0/common-2.0.jar"), "同名不同 group 依赖不能误替换: {cp}");
        assert!(cp.contains("/repo/com/acme/common/3.0/common-3.0.jar"), "同名不同 version 依赖必须保留: {cp}");
        assert!(cp.contains("/libs/common-2.0.jar"), "坐标未知的 jar 必须保留原始依赖: {cp}");
    }

    #[test]
    fn exploded_classpath_keeps_only_startup_module_when_unrelated_not_in_deps() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file("common/pom.xml", "<project><artifactId>common</artifactId><version>1</version></project>");
        let p = mock.invocation().project().unwrap();
        let c = config_with_extra_module();
        let cp = build_classpath(&p, "/project", &c, "/deps/a.jar").unwrap();
        assert_eq!(cp, "/project/app/target/classes:/deps/a.jar", "{cp}");
        assert!(!cp.contains("common"), "启动模块不依赖的本地模块不能拼入: {cp}");
    }

    #[test]
    fn write_argfile_writes_stable_escaped_argfile_and_returns_path() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        let p = mock.invocation().project().unwrap();
        let c = crate::tests::config();
        let path = write_exploded_argfile(
            &p, "C:\\work\\project\\", &c,
            &["-javaagent:C:/Echo/echo-agent.jar".into()],
            &["-Dspring.profiles.active=dev".into()],
            "demo.App", &["--one".into()],
            "C:\\deps\\a.jar;C:\\deps\\b.jar",
        ).unwrap();
        assert_eq!(path, "C:/work/project/.echo-agent/runtime.argfile");
        let content = p.read_file(ARGFILE).unwrap();
        assert!(content.contains("-javaagent:C:/Echo/echo-agent.jar\n"), "{content}");
        assert!(content.contains("-Dspring.profiles.active=dev\n"), "{content}");
        assert!(content.contains("-cp \"C:/work/project/app/target/classes;C:\\\\deps\\\\a.jar;C:\\\\deps\\\\b.jar\"\n"), "{content}");
        assert!(content.contains("\ndemo.App\n--one\n"), "{content}");
    }

    #[test]
    fn deps_classpath_args_uses_module_pl_and_runtime_scope() {
        let args = deps_classpath_args("yudao-server/pom.xml", ".echo-agent/deps.cp");
        for expected in [
            "-pl", "yudao-server", "dependency:build-classpath",
            "-Dmdep.outputFile=.echo-agent/deps.cp", "-DincludeScope=runtime",
        ] {
            assert!(args.iter().any(|arg| arg == expected), "missing {expected}: {args:?}");
        }
        assert_eq!(args.iter().filter(|arg| arg.as_str() == "-pl").count(), 1, "{args:?}");
    }

    #[test]
    fn deps_classpath_args_omits_pl_for_root_pom() {
        let args = deps_classpath_args("pom.xml", ".echo-agent/deps.cp");
        assert!(!args.iter().any(|arg| arg == "-pl" || arg.is_empty()), "root pom must not pass empty -pl: {args:?}");
        assert!(args.iter().any(|arg| arg == "dependency:build-classpath"), "{args:?}");
        assert!(args.iter().any(|arg| arg == "-Dmdep.outputFile=.echo-agent/deps.cp"), "{args:?}");
        assert!(args.iter().any(|arg| arg == "-DincludeScope=runtime"), "{args:?}");
    }

    #[test]
    fn deps_maven_args_uses_startup_module_with_am_and_temp_output() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><modules><module>app</module><module>common</module></modules></project>");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        let p = mock.invocation().project().unwrap();
        let mut c = crate::tests::config();
        c.pom = "app/pom.xml".into();
        c.compile_args = vec!["-Pdev".into(), "-DskipTests".into(), "compile".into()];
        let args = deps_maven_args(&p, &c);
        assert_eq!(&args[..5], &["-f", "pom.xml", "-pl", "app", "-am"][..], "{args:?}");
        assert!(args.contains(&"-Pdev".to_string()), "{args:?}");
        assert!(args.contains(&"-DincludeScope=runtime".to_string()), "{args:?}");
        assert!(args.iter().any(|a| a == "-Dmdep.outputFile=target/echo-deps.cp"), "{args:?}");
        assert_eq!(deps_temp_rel(&c), "app/target/echo-deps.cp");
    }

    #[test]
    fn deps_maven_args_uses_pl_am_for_nested_startup_module() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><modules><module>services</module></modules></project>");
        mock.add_file("services/pom.xml", "<project><modules><module>app</module><module>lib</module></modules></project>");
        mock.add_file("services/app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file("services/lib/pom.xml", "<project><artifactId>lib</artifactId></project>");
        let p = mock.invocation().project().unwrap();
        let mut c = crate::tests::config();
        c.pom = "services/app/pom.xml".into();
        let args = deps_maven_args(&p, &c);
        assert_eq!(&args[..5], &["-f", "pom.xml", "-pl", "services/app", "-am"][..], "{args:?}");
        assert_eq!(deps_temp_rel(&c), "services/app/target/echo-deps.cp");
    }

    #[test]
    fn exploded_classpath_windows_paths_match_coordinates_and_reactor_classes() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("C:/work demo/project");
        mock.add_file("pom.xml", "<project><groupId>com.acme</groupId><artifactId>root</artifactId><version>1.0</version></project>");
        mock.add_file("app/pom.xml", "<project><parent><groupId>com.acme</groupId><artifactId>root</artifactId><version>1.0</version></parent><artifactId>app</artifactId></project>");
        mock.add_file("common/pom.xml", "<project><parent><groupId>com.acme</groupId><artifactId>root</artifactId><version>1.0</version></parent><artifactId>common</artifactId></project>");
        let p = mock.invocation().project().unwrap();
        let mut c = config_with_extra_module();
        c.modules[0].path = "app".into();
        c.modules.retain(|m| m.enabled);
        let cp = build_classpath(
            &p,
            "C:\\work demo\\project\\",
            &c,
            "C:\\Users\\me\\.m2\\repository\\com\\acme\\common\\1.0\\common-1.0.jar;C:\\Users\\me\\.m2\\repository\\com\\other\\common\\1.0\\common-1.0.jar;C:\\libs\\tool.jar",
        ).unwrap();
        assert_eq!(
            cp,
            "C:/work demo/project/app/target/classes;C:/work demo/project/common/target/classes;C:\\Users\\me\\.m2\\repository\\com\\other\\common\\1.0\\common-1.0.jar;C:\\libs\\tool.jar"
        );
    }

    #[test]
    fn collect_deps_output_rejects_missing_or_empty_and_clears_temp() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        let p = mock.invocation().project().unwrap();
        let mut c = crate::tests::config();
        c.pom = "app/pom.xml".into();
        assert!(collect_deps_output(&p, "/project", &c).is_err(), "输出丢失必须失败");
        mock.add_file("app/target/echo-deps.cp", "   \n");
        assert!(collect_deps_output(&p, "/project", &c).is_err(), "空依赖文件必须失败");
        assert!(p.exists(DEPS_FILE).map(|v| !v).unwrap_or(true), "失败不能写入 deps.cp");
        mock.add_file("app/target/echo-deps.cp", "/a.jar\n");
        assert_eq!(collect_deps_output(&p, "/project", &c).unwrap(), "/a.jar");
        assert_eq!(p.read_file(DEPS_FILE).unwrap(), "/a.jar");
        assert_eq!(p.read_file("app/target/echo-deps.cp").unwrap(), "");
    }

    #[test]
    fn fingerprint_changes_for_pom_profile_jdk_config_but_not_plain_java() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("pom.xml", "<project><artifactId>app</artifactId><version>1</version></project>");
        mock.add_file("app/pom.xml", "<project><parent><artifactId>root</artifactId><version>1</version><relativePath>../pom.xml</relativePath></parent><artifactId>app</artifactId></project>");
        mock.add_file("common/pom.xml", "<project><parent><artifactId>root</artifactId><version>1</version><relativePath>../pom.xml</relativePath></parent><artifactId>common</artifactId></project>");
        mock.add_file("app/src/main/java/demo/App.java", "class App { int x = 1; }");
        let p = mock.invocation().project().unwrap();
        let mut c = crate::tests::config();
        c.pom = "app/pom.xml".into();
        let mut common = c.modules[0].clone();
        common.path = "common".into();
        c.modules.push(common);
        let base = fingerprint(&p, "/project", &c);
        mock.add_file("app/src/main/java/demo/App.java", "class App { int x = 2; }");
        assert_eq!(base, fingerprint(&p, "/project", &c), "普通 Java 修改不能让依赖缓存失效");
        c.profile_mode = Some("manual".into());
        c.profile = "dev".into();
        assert_ne!(base, fingerprint(&p, "/project", &c), "profile 变化必须失效");
        let mut c2 = c.clone();
        c2.pom = "pom.xml".into();
        assert_ne!(base, fingerprint(&p, "/project", &c2), "启动模块变化必须失效");
        mock.add_file("app/pom.xml", "<project><parent><artifactId>root</artifactId><version>2</version><relativePath>../pom.xml</relativePath></parent><artifactId>app</artifactId></project>");
        assert_ne!(base, fingerprint(&p, "/project", &c), "POM 链变化必须失效");
        mock.add_file("pom.xml", "<project><artifactId>app</artifactId><version>2</version></project>");
        assert_ne!(base, fingerprint(&p, "/project", &c), "父 POM 变化必须失效");
        mock.add_file("common/pom.xml", "<project><parent><artifactId>root</artifactId><version>1</version><relativePath>../pom.xml</relativePath></parent><artifactId>common</artifactId><dependencies><dependency><artifactId>x</artifactId></dependency></dependencies></project>");
        assert_ne!(base, fingerprint(&p, "/project", &c), "依赖模块 POM 变化必须失效");
        let mut c3 = c.clone();
        c3.jvm_args.push("-Xmx1g".into());
        assert_ne!(base, fingerprint(&p, "/project", &c3), "配置变化必须失效");
        mock.set_setting("javaPath", "\"C:/jdk17/bin/java.exe\"");
        assert_ne!(base, fingerprint(&p, "/project", &c), "JDK 变化必须失效");
    }

    #[test]
    fn fixture_exploded_argfile_from_env() {
        let Some(dir) = std::env::var_os("ECHO_EXPLODED_FIXTURE") else { return; };
        let root_dir = std::path::PathBuf::from(dir);
        let spec_text = std::fs::read_to_string(root_dir.join(".echo-agent/fixture.json")).unwrap();
        let spec: serde_json::Value = serde_json::from_str(&spec_text).unwrap();
        let root = spec["root"].as_str().unwrap().to_owned();
        let pom = spec["pom"].as_str().unwrap().to_owned();
        let main_class = spec["main_class"].as_str().unwrap().to_owned();
        let deps_file = spec["deps_file"].as_str().unwrap().to_owned();
        let modules: Vec<String> = spec["modules"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project(&root);
        for rel in std::iter::once("pom.xml".to_owned()).chain(modules.iter().map(|m| format!("{m}/pom.xml"))) {
            let path = root_dir.join(&rel);
            if path.exists() {
                mock.add_file(&rel, &std::fs::read_to_string(&path).unwrap());
            }
        }
        let deps = std::fs::read_to_string(root_dir.join(&deps_file)).unwrap();
        let p = mock.invocation().project().unwrap();
        let mut c = crate::tests::config();
        c.engine = "debug".into();
        c.launch = "java".into();
        c.pom = pom;
        c.modules.clear();
        for module in &modules {
            let mut m = crate::tests::config().modules[0].clone();
            m.path = module.clone();
            m.classes = vec!["target/classes".into()];
            c.modules.push(m);
        }
        let arg_strings = |key: &str| -> Vec<String> {
            spec[key].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default()
        };
        c.app_args = arg_strings("app_args");
        let path = write_exploded_argfile(
            &p, &root, &c, &arg_strings("agent"), &arg_strings("jvm"), &main_class, &c.app_args, &deps,
        ).unwrap();
        let content = p.read_file(ARGFILE).unwrap();
        let real = root_dir.join(ARGFILE);
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, content).unwrap();
        eprintln!("EXPLODED_ARGFILE={}", real.display());
        assert_eq!(path, format!("{}/{}", normalize_abs(&root), ARGFILE));
    }
}
