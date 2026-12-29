//! 文件级增量编译：直接调 `jdk.compiler`，绕开 Maven 的 52 模块 reactor 遍历。
//!
//! 任何一步不满足（模块归属不明、classpath 生成失败、javac 非零退出）都返回
//! `Ok(false)`，由调用方回退到原来的 Maven 编译，所以行为永远不会比之前差。
//!
//! classpath 由 Maven 生成一次（约 4 秒）并缓存在插件 storage，之后每次编译只付
//! javac 的 JVM 启动开销（约 1.3 秒）。进程走已有授权的 `process:java` 白名单，
//! 用 `-m jdk.compiler/com.sun.tools.javac.Main` 调编译器，不需要额外授权 `process:javac`。
use super::*;
use std::collections::BTreeMap;

type Cps = BTreeMap<String, String>;

const CP_PREFIX: &str = "cp:project:";
/// 单项目快速编译准备缓存：classpath 与编译 release；按配置内容 + deps.cp 内容失效，
/// 并在配置保存、POM 事件、依赖重新生成/清理时显式失效。
const PREPARE_CACHE_PREFIX: &str = "fast:prepare:project:";
/// 短进程 javac 的低启动开销 JVM 参数；不传 -proc:none，注解处理保持默认开启。
const JAVAC_JVM_ARGS: &[&str] = &[
    "-XX:TieredStopAtLevel=1",
    "-XX:+UseSerialGC",
    "-Xshare:auto",
    "-XX:-UsePerfData",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedClasspath {
    key: String,
    cp: String,
    release: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PackageDecl {
    Known(String),
    Uncertain,
}

fn is_java_ident_start(ch: char) -> bool {
    ch == '_' || ch == '$' || ch.is_alphabetic()
}

fn is_java_ident_part(ch: char) -> bool {
    is_java_ident_start(ch) || ch.is_ascii_digit()
}

fn skip_java_space_and_comments(chars: &[char], i: &mut usize) -> bool {
    loop {
        while *i < chars.len() && (chars[*i].is_whitespace() || chars[*i] == '\u{feff}') {
            *i += 1;
        }
        if *i + 1 < chars.len() && chars[*i] == '/' && chars[*i + 1] == '/' {
            *i += 2;
            while *i < chars.len() && chars[*i] != '\n' && chars[*i] != '\r' {
                *i += 1;
            }
            continue;
        }
        if *i + 1 < chars.len() && chars[*i] == '/' && chars[*i + 1] == '*' {
            *i += 2;
            let mut closed = false;
            while *i + 1 < chars.len() {
                if chars[*i] == '*' && chars[*i + 1] == '/' {
                    *i += 2;
                    closed = true;
                    break;
                }
                *i += 1;
            }
            if !closed {
                *i = chars.len();
                return false;
            }
            continue;
        }
        return true;
    }
}

fn starts_java_keyword(chars: &[char], i: usize, keyword: &str) -> bool {
    let kw: Vec<char> = keyword.chars().collect();
    if i + kw.len() > chars.len() || chars[i..i + kw.len()] != kw[..] {
        return false;
    }
    chars.get(i + kw.len()).is_none_or(|ch| !is_java_ident_part(*ch))
}

/// 以源码中的 `package` 声明为准；跳过注释，识别无包，无法确认时返回 Uncertain。
pub(super) fn declared_package(source: &str) -> PackageDecl {
    let chars: Vec<char> = source.chars().collect();
    let mut i = 0usize;
    if !skip_java_space_and_comments(&chars, &mut i) {
        return PackageDecl::Uncertain;
    }
    if i >= chars.len() {
        return PackageDecl::Known(String::new());
    }
    if !starts_java_keyword(&chars, i, "package") {
        return PackageDecl::Known(String::new());
    }
    i += "package".len();
    if !skip_java_space_and_comments(&chars, &mut i) {
        return PackageDecl::Uncertain;
    }
    let mut name = String::new();
    loop {
        if i >= chars.len() || !is_java_ident_start(chars[i]) {
            return PackageDecl::Uncertain;
        }
        let start = i;
        while i < chars.len() && is_java_ident_part(chars[i]) {
            i += 1;
        }
        name.extend(&chars[start..i]);
        if !skip_java_space_and_comments(&chars, &mut i) {
            return PackageDecl::Uncertain;
        }
        if i < chars.len() && chars[i] == '.' {
            name.push('.');
            i += 1;
            if !skip_java_space_and_comments(&chars, &mut i) {
                return PackageDecl::Uncertain;
            }
            continue;
        }
        break;
    }
    if i < chars.len() && chars[i] == ';' {
        PackageDecl::Known(name)
    } else {
        PackageDecl::Uncertain
    }
}

/// 跳过空白与注释后是否仍有 Java 代码（整文件被注释或为空时 javac 不会产出 class）。
pub(super) fn has_java_code(source: &str) -> bool {
    let chars: Vec<char> = source.chars().collect();
    let mut i = 0usize;
    skip_java_space_and_comments(&chars, &mut i) && i < chars.len()
}

/// 按源码声明计算目标 class（模块相对路径）；整文件无代码或声明无法确认时返回 None。
pub(super) fn declared_class_rel(classes_rel: &str, source_under_src: &str, source_text: &str) -> Option<String> {
    if !has_java_code(source_text) {
        return None;
    }
    let stem = source_under_src.strip_suffix(".java")?;
    let file_name = stem.rsplit('/').next()?;
    let package = match declared_package(source_text) {
        PackageDecl::Known(package) => package,
        PackageDecl::Uncertain => return None,
    };
    let package_path = if package.is_empty() { String::new() } else { format!("{}/", package.replace('.', "/")) };
    Some(format!("{}/{}{}.class", classes_rel.trim_end_matches('/'), package_path, file_name))
}

/// 源码目录路径对应的旧 class（用于发现迁包后被废弃的旧产物）。
pub(super) fn path_class_rel(classes_rel: &str, source_under_src: &str) -> Option<String> {
    let stem = source_under_src.strip_suffix(".java")?;
    Some(format!("{}/{}.class", classes_rel.trim_end_matches('/'), stem))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Punct(char),
}

/// 轻量 Java 词法扫描：跳过注释、字符串（含文本块）与字符字面量，只保留标识符与标点，
/// 用于在不依赖编译器的情况下识别源码中声明的主类/嵌套类/局部类候选。
fn java_tokens(source: &str) -> Vec<Tok> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() || ch == '\u{feff}' {
            i += 1;
            continue;
        }
        if ch == '/' && i + 1 < chars.len() {
            if chars[i + 1] == '/' {
                i += 2;
                while i < chars.len() && chars[i] != '\n' && chars[i] != '\r' {
                    i += 1;
                }
                continue;
            }
            if chars[i + 1] == '*' {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(chars.len());
                continue;
            }
        }
        if ch == '"' {
            if i + 2 < chars.len() && chars[i + 1] == '"' && chars[i + 2] == '"' {
                i += 3;
                while i + 2 < chars.len() && !(chars[i] == '"' && chars[i + 1] == '"' && chars[i + 2] == '"') {
                    i += if chars[i] == '\\' { 2 } else { 1 };
                }
                i = (i + 3).min(chars.len());
                continue;
            }
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if ch == '\'' {
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == '\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if is_java_ident_start(ch) {
            let start = i;
            i += 1;
            while i < chars.len() && is_java_ident_part(chars[i]) {
                i += 1;
            }
            tokens.push(Tok::Ident(chars[start..i].iter().collect()));
            continue;
        }
        if ch.is_ascii_digit() {
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '.') {
                i += 1;
            }
            continue;
        }
        tokens.push(Tok::Punct(ch));
        i += 1;
    }
    tokens
}

/// 识别源码中声明的顶层/嵌套/局部类名（不含匿名类 `$1`），返回 `Outer$Inner` 形式。
fn nested_type_full_names(source: &str) -> Vec<String> {
    let tokens = java_tokens(source);
    let mut names: Vec<String> = Vec::new();
    let mut scopes: Vec<Option<String>> = Vec::new();
    let mut pending: Option<String> = None;
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            Tok::Punct('{') => {
                if let Some(simple) = pending.take() {
                    let mut chain: Vec<String> = scopes.iter().filter_map(|s| s.clone()).collect();
                    chain.push(simple.clone());
                    let joined = chain.join("$");
                    if !names.contains(&joined) {
                        names.push(joined);
                    }
                    scopes.push(Some(simple));
                } else {
                    scopes.push(None);
                }
            }
            Tok::Punct('}') => {
                scopes.pop();
            }
            Tok::Ident(word) if matches!(word.as_str(), "class" | "interface" | "enum" | "record") => {
                // `.class` 是类字面量，不是类型声明。
                let prev_is_dot = i > 0 && matches!(tokens[i - 1], Tok::Punct('.'));
                if !prev_is_dot {
                    let name_idx = i + 1;
                    let next = tokens.get(name_idx);
                    let contextual_ok = word != "record"
                        || matches!(tokens.get(name_idx + 1), Some(Tok::Punct('(')) | Some(Tok::Punct('<')));
                    if contextual_ok {
                        if let Some(Tok::Ident(name)) = next {
                            pending = Some(name.clone());
                            i = name_idx + 1;
                            continue;
                        }
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    names
}

/// 按源码声明列出本次源码可能产出的 class（主类 + 嵌套/局部类），供编译前后 ABI 对比。
pub(super) fn declared_class_rels(classes_rel: &str, source_under_src: &str, source_text: &str) -> Vec<String> {
    if !has_java_code(source_text) {
        return Vec::new();
    }
    let mut rels = Vec::new();
    if let Some(primary) = declared_class_rel(classes_rel, source_under_src, source_text) {
        rels.push(primary);
    }
    let package = match declared_package(source_text) {
        PackageDecl::Known(package) => package,
        PackageDecl::Uncertain => return rels,
    };
    let package_dir = if package.is_empty() { String::new() } else { format!("{}/", package.replace('.', "/")) };
    let classes = classes_rel.trim_end_matches('/');
    for full in nested_type_full_names(source_text) {
        let rel = format!("{classes}/{package_dir}{full}.class");
        if !rels.contains(&rel) {
            rels.push(rel);
        }
    }
    rels
}

fn load_cp(root: &str) -> Cps {
    scoped_get(CP_PREFIX, root).ok().flatten()
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default()
}

fn save_cp(root: &str, cps: &Cps) {
    if let Ok(j) = serde_json::to_string(cps) { let _ = scoped_set(CP_PREFIX, root, &j); }
}

fn prepare_cache_key(c: &Config, deps_cp: &str) -> String {
    let config = serde_json::to_string(c).unwrap_or_default();
    format!("{}\n{}", stable_hash128(&format!("{config}\n{deps_cp}")).0, deps_cp.len())
}

fn cached_classpath(root: &str, c: &Config, deps_cp: &str) -> Option<CachedClasspath> {
    let key = prepare_cache_key(c, deps_cp);
    let raw = scoped_get(PREPARE_CACHE_PREFIX, root).ok().flatten()?;
    let cached: CachedClasspath = serde_json::from_str(&raw).ok()?;
    (cached.key == key).then_some(cached)
}

fn store_classpath(root: &str, c: &Config, deps_cp: &str, cp: String, release: Option<String>) {
    let cached = CachedClasspath { key: prepare_cache_key(c, deps_cp), cp, release };
    if let Ok(j) = serde_json::to_string(&cached) { let _ = scoped_set(PREPARE_CACHE_PREFIX, root, &j); }
}

/// POM/配置/依赖变化后丢弃准备缓存，下一次编译重新生成 classpath 与 release；
/// 常驻 javac 空闲立即释放，有在途请求时等本次结果返回后再释放旧进程。
pub(super) fn invalidate(root: &str) {
    crate::compiler::release(root);
    let _ = scoped_delete(PREPARE_CACHE_PREFIX, root);
    let _ = scoped_delete(CP_PREFIX, root);
}

fn norm(p: &str) -> String { p.replace('\\', "/").trim_start_matches("//?/").to_owned() }

/// 模块为空时不要产生前导斜杠，否则会写到项目外的 `\target`。
fn under(module: &str, rel: &str) -> String {
    if module.is_empty() { rel.to_owned() } else { format!("{module}/{rel}") }
}

/// 绝对路径按「最长前缀」归属到已启用模块，返回模块相对路径。
fn module_of(root: &str, path: &str, c: &Config) -> Option<String> {
    let root = norm(root);
    let path = norm(path);
    let fold = super::windows_fs(&root) || super::windows_fs(&path);
    let rel = if fold {
        let prefix = format!("{}/", root.trim_end_matches('/')).to_ascii_lowercase();
        let lower = path.to_ascii_lowercase();
        if !lower.starts_with(&prefix) { return None; }
        path[prefix.len()..].to_owned()
    } else {
        path.strip_prefix(&format!("{}/", root.trim_end_matches('/')))?.to_owned()
    };
    let mut best: Option<String> = None;
    for m in c.modules.iter().filter(|m| m.enabled) {
        let Ok(module) = relative(&m.path) else { continue };
        let prefix = if module.is_empty() { String::new() } else { format!("{module}/") };
        let matched = if prefix.is_empty() {
            true
        } else if fold {
            rel.to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase())
        } else {
            rel.starts_with(&prefix)
        };
        if matched && best.as_ref().map_or(true, |b| module.len() > b.len()) {
            best = Some(module);
        }
    }
    best
}

/// 从 pom 里读编译目标版本。只认纯数字值，`${...}` 占位符一律跳过，宁可退回
/// Maven 也不猜。
fn java_release(p: &Project, c: &Config) -> Option<String> {
    let pom = if c.pom.is_empty() { "pom.xml".to_owned() } else { c.pom.clone() };
    let text = p.read_file(&pom).ok()?;
    for key in ["<java.version>", "<maven.compiler.source>", "<maven.compiler.release>"] {
        let Some(i) = text.find(key) else { continue };
        let rest = &text[i + key.len()..];
        let Some(j) = rest.find('<') else { continue };
        let v = rest[..j].trim();
        if !v.is_empty() && v.chars().next().is_some_and(|ch| ch.is_ascii_digit()) && v.len() <= 2 {
            return Some(v.to_owned());
        }
    }
    None
}

/// 后台 javac 任务描述：只写稳定 argfile 并由宿主 Run 配置启动 java，不在回调内同步执行进程。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Prepared {
    pub(super) module: String,
    pub(super) files: Vec<String>,
    pub(super) argfile: String,
    pub(super) args: Vec<String>,
    pub(super) baseline: Vec<TargetBaseline>,
}

/// 本轮编译前目标 class 的存在性、修改时间（秒）与必要时的内容指纹，用于确认产物确实被本轮编译更新。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TargetBaseline {
    pub(super) class: String,
    #[serde(default)]
    pub(super) existed: bool,
    #[serde(default)]
    pub(super) modified: Option<u64>,
    /// 仅当修改时间缺失或等于编译前当前秒时读取的 FNV-1a 内容指纹（含长度混合）。
    #[serde(default)]
    pub(super) content: Option<u64>,
}

#[cfg(test)]
thread_local! {
    static TEST_MODIFIED: std::cell::RefCell<BTreeMap<String, Option<u64>>> = const { std::cell::RefCell::new(BTreeMap::new()) };
}

#[cfg(test)]
pub(super) fn set_test_modified(path: &str, modified: Option<u64>) {
    TEST_MODIFIED.with(|map| { map.borrow_mut().insert(path.to_owned(), modified); });
}

fn quote_argfile(value: &str) -> String {
    if value.contains([' ', '\t', '"', '\'', '\\', '#']) {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_owned()
    }
}

fn is_abs_path(path: &str) -> bool {
    let b = path.as_bytes();
    path.starts_with('/') || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'/')
}

fn source_abs(root_abs: &str, file: &str) -> String {
    let path = norm(file);
    if is_abs_path(&path) { path } else { norm(&join(root_abs, &path)) }
}

fn source_under_src(file: &str) -> Option<(String, String)> {
    let path = norm(file);
    let lower = path.to_ascii_lowercase();
    let (idx, marker_len) = if let Some(idx) = lower.find("/src/main/java/") {
        (idx, "/src/main/java/".len())
    } else if let Some(idx) = lower.find("src/main/java/") {
        (idx, "src/main/java/".len())
    } else {
        return None;
    };
    let rel = path[idx + marker_len..].to_owned();
    if !rel.to_ascii_lowercase().ends_with(".java") { return None; }
    Some((path, rel))
}

fn current_modified(p: &Project, path: &str) -> Option<Option<u64>> {
    #[cfg(test)]
    {
        let overridden = TEST_MODIFIED.with(|map| map.borrow().get(path).cloned());
        if let Some(value) = overridden {
            return matches!(p.exists(path), Ok(true)).then_some(value);
        }
    }
    match p.stat(path) {
        Ok(stat) if matches!(stat.kind, openidea_plugin::FileKind::File) => Some(stat.modified),
        _ => None,
    }
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn content_fingerprint(p: &Project, path: &str) -> Option<u64> {
    let bytes = p.read_bytes(path).ok()?;
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in &bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Some(hash ^ (bytes.len() as u64).rotate_left(32))
}

fn baseline_entry(p: &Project, class_rel: &str) -> TargetBaseline {
    match current_modified(p, class_rel) {
        Some(modified) => {
            // 时间戳能区分先后时不必读取 class；仅缺失或落在编译前当前秒（同秒可能重写）才捕获内容指纹。
            let content = match modified {
                None => content_fingerprint(p, class_rel),
                Some(ts) if ts == now_seconds() => content_fingerprint(p, class_rel),
                Some(_) => None,
            };
            TargetBaseline { class: class_rel.to_owned(), existed: true, modified, content }
        }
        None => TargetBaseline {
            class: class_rel.to_owned(),
            existed: false,
            modified: None,
            content: None,
        },
    }
}

fn same_class_path(a: &str, b: &str) -> bool {
    if super::windows_fs(a) || super::windows_fs(b) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn capture_module_baselines(p: &Project, module: &str, files: &[String]) -> Vec<TargetBaseline> {
    let classes = under(module, "target/classes");
    let mut out: Vec<TargetBaseline> = Vec::new();
    for file in files {
        let Some((path, rel)) = source_under_src(file) else { continue; };
        if !norm(file).to_ascii_lowercase().ends_with(".java") { continue; }
        let Ok(text) = p.read_file(&path) else { continue; };
        let Some(class_rel) = declared_class_rel(&classes, &rel, &text) else { continue; };
        if out.iter().any(|item| same_class_path(&item.class, &class_rel)) { continue; }
        out.push(baseline_entry(p, &class_rel));
    }
    out
}

/// 为可能回退 Maven 的编译预存目标 class 基线；不属于任何启用模块或无法确认声明的文件跳过。
pub(super) fn capture_project_baselines(p: &Project, root: &str, c: &Config, files: &[String]) -> Vec<TargetBaseline> {
    let mut out: Vec<TargetBaseline> = Vec::new();
    for file in files {
        if !norm(file).to_ascii_lowercase().ends_with(".java") { continue; }
        let Some(module) = module_of(root, file, c) else { continue; };
        for entry in capture_module_baselines(p, &module, std::slice::from_ref(file)) {
            if !out.iter().any(|item| same_class_path(&item.class, &entry.class)) {
                out.push(entry);
            }
        }
    }
    out
}

/// 目标 class 必须存在，并且相对本轮编译前确实更新：时间戳推进直接通过；
/// 同秒或无时间戳时仅在编译前已捕获内容指纹且当前内容变化时通过，不误报未更新产物。
pub(super) fn target_updated_since(p: &Project, class_rel: &str, baseline: &[TargetBaseline]) -> bool {
    let Some(base) = baseline.iter().find(|item| same_class_path(&item.class, class_rel)) else {
        return matches!(p.exists(class_rel), Ok(true));
    };
    let Some(current) = current_modified(p, class_rel) else { return false; };
    if !base.existed { return true; }
    if let (Some(before), Some(now)) = (base.modified, current) {
        if now > before { return true; }
    }
    match base.content {
        Some(before) => content_fingerprint(p, class_rel).is_some_and(|now| now != before),
        None => false,
    }
}

/// 基于启动模块 runtime 依赖缓存准备一次后台 javac；不调用 Maven/javac。
/// `None` 表示 classpath 缓存不可用或多模块/无关模块不满足，由调用方回退后台 Maven。
pub(super) fn prepare(p: &Project, root: &str, c: &Config, files: &[String], deps_cp: &str) -> Option<Prepared> {
    if files.is_empty() { return None; }
    let mut by_module: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in files {
        let m = module_of(root, f, c)?;
        by_module.entry(m).or_default().push(f.clone());
    }
    if by_module.len() != 1 { return None; }
    let (module, list) = by_module.into_iter().next()?;
    let cached = match cached_classpath(root, c, deps_cp) {
        Some(cached) => cached,
        None => {
            let cp = exploded::build_classpath(p, root, c, deps_cp).ok()?;
            let release = java_release(p, c);
            store_classpath(root, c, deps_cp, cp.clone(), release.clone());
            CachedClasspath { key: String::new(), cp, release }
        }
    };
    let cp = cached.cp;
    let release = cached.release;
    // 只允许编译进入启动模块依赖 classpath 的模块；无关模块回退 Maven。
    let classes_key = norm(&join(&exploded::normalize_abs(root), &under(&module, "target/classes")));
    let in_classpath = cp.split(if exploded::looks_windows(&exploded::normalize_abs(root)) { ';' } else { ':' })
        .any(|e| norm(e.trim()).eq_ignore_ascii_case(&classes_key));
    if !in_classpath { return None; }
    let argfile = exploded::JAVAC_FILE;
    let classes = under(&module, "target/classes");
    let root_abs = exploded::normalize_abs(root);
    let abs_classes = norm(&join(&root_abs, &classes));
    let mut text = String::from("-nowarn\n-encoding\nUTF-8\n");
    if let Some(r) = release {
        text.push_str(&format!("-source\n{r}\n-target\n{r}\n"));
    }
    text.push_str("-cp\n");
    text.push_str(&quote_argfile(&cp));
    text.push_str("\n-d\n");
    text.push_str(&quote_argfile(&abs_classes));
    text.push('\n');
    for f in &list {
        text.push_str(&quote_argfile(&source_abs(&root_abs, f)));
        text.push('\n');
    }
    p.write_file(argfile, &text).ok()?;
    let abs = join(&exploded::normalize_abs(root), argfile);
    let baseline = capture_module_baselines(p, &module, &list);
    Some(Prepared {
        module,
        files: list,
        argfile: abs.clone(),
        baseline,
        args: JAVAC_JVM_ARGS
            .iter()
            .map(|arg| (*arg).to_owned())
            .chain([
                "-m".to_owned(),
                "jdk.compiler/com.sun.tools.javac.Main".to_owned(),
                format!("@{abs}"),
            ])
            .collect(),
    })
}

/// javac 退出 0 不等于产物就绪：逐个核对本次源文件按 package 声明对应的目标 class 是否存在且已更新。
#[cfg(test)]
pub(super) fn verify_outputs(p: &Project, module: &str, files: &[String]) -> bool {
    verify_outputs_with_baseline(p, module, files, &[])
}

pub(super) fn verify_outputs_with_baseline(
    p: &Project,
    module: &str,
    files: &[String],
    baseline: &[TargetBaseline],
) -> bool {
    let classes = under(module, "target/classes");
    let mut checked = 0usize;
    for file in files {
        let Some((path, rel)) = source_under_src(file) else { continue; };
        if !norm(file).to_ascii_lowercase().ends_with(".java") { continue; }
        let Ok(text) = p.read_file(&path) else { return false; };
        let Some(class_rel) = declared_class_rel(&classes, &rel, &text) else { return false; };
        checked += 1;
        if !matches!(p.exists(&class_rel), Ok(true)) { return false; }
        if !target_updated_since(p, &class_rel, baseline) { return false; }
    }
    checked > 0
}

#[cfg(test)]
pub(super) fn verify_prepared(p: &Project, prepared: &Prepared) -> bool {
    verify_outputs_with_baseline(p, &prepared.module, &prepared.files, &prepared.baseline)
}

/// 重置项目配置时丢弃 classpath 缓存。
pub(super) fn clear(root: &str) { invalidate(root); }

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    #[test]
    fn module_lookup_picks_longest_prefix_and_ignores_unselected() {
        let c = crate::tests::config();
        assert_eq!(module_of("/p", "/p/app/src/main/java/A.java", &c).as_deref(), Some("app"));
        assert_eq!(module_of("/p", "/p/app/src/main/java/A.java".replace("/p/app", "/p/app2").as_str(), &c), None);
        assert_eq!(module_of("/q", "/p/app/src/main/java/A.java", &c), None);
    }

    #[test]
    fn module_lookup_ignores_case_but_preserves_configured_spelling_on_windows() {
        let mut c = crate::tests::config();
        c.modules = vec![Module {
            path: "ruoyi-modules/ruoyi-oaV2".into(), enabled: true, classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()], rebel_file: "src/main/resources/rebel.xml".into(),
        }];
        assert_eq!(
            module_of("C:/Project", "C:/Project/RUOYI-MODULES/RUOYI-OAV2/src/main/java/demo/Oa.java", &c).as_deref(),
            Some("ruoyi-modules/ruoyi-oaV2"),
            "比较忽略大小写，但返回配置里的原始模块拼写用于后续操作"
        );
        assert_eq!(
            module_of("/project", "/project/app/src/main/java/A.java", &c),
            None,
            "POSIX 路径仍区分大小写"
        );
    }

    #[test]
    fn cache_is_per_project() {
        let _mock = MockHost::install();
        save_cp("/p", &Cps::from([("app".to_string(), "libs".to_string())]));
        assert_eq!(load_cp("/p").get("app").map(String::as_str), Some("libs"));
        assert!(load_cp("/other").is_empty());
        clear("/p");
        assert!(load_cp("/p").is_empty());
    }

    #[test]
    fn verify_outputs_requires_target_class_after_javac_exit_zero() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        mock.add_file("app/src/main/java/demo/App.java", "package demo; class App {}");
        let p = mock.invocation().project().unwrap();
        let files = vec!["/project/app/src/main/java/demo/App.java".to_owned()];
        assert!(!verify_outputs(&p, "app", &files), "javac 退出 0 但目标 class 缺失不能算成功");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        assert!(verify_outputs(&p, "app", &files));
    }

    #[test]
    fn declared_package_ignores_comments_and_distinguishes_no_package_uncertain() {
        assert_eq!(declared_package("// package old.pkg;\n/* package also.old; */\npackage new.pkg;\nclass A {}"), PackageDecl::Known("new.pkg".into()));
        assert_eq!(declared_package("/* package old; */ class A {}"), PackageDecl::Known(String::new()));
        assert_eq!(declared_package("class A {}"), PackageDecl::Known(String::new()));
        assert_eq!(declared_package("package broken"), PackageDecl::Uncertain);
        assert_eq!(declared_package("/* unterminated package x;"), PackageDecl::Uncertain);
    }

    #[test]
    fn comment_only_or_empty_java_file_requires_no_class_output() {
        assert!(!has_java_code(""));
        assert!(!has_java_code("   \n\t// comment only\n"));
        assert!(!has_java_code("/*\npackage demo;\npublic class MrpHeaderStrategy {}\n*/"));
        assert!(!has_java_code("/* unterminated"));
        assert!(has_java_code("/* package old; */ class A {}"));
        assert_eq!(declared_class_rel("app/target/classes", "demo/MrpHeaderStrategy.java", "/* package demo; public class MrpHeaderStrategy {} */"), None);
        assert!(declared_class_rels("app/target/classes", "demo/MrpHeaderStrategy.java", "/* package demo; public class MrpHeaderStrategy {} */").is_empty());
    }

    #[test]
    fn verify_outputs_uses_declared_package_not_source_directory() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        mock.add_file(
            "app/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java",
            "package org.dromara.system.service.impl; public class TemplateConstructionServiceImpl {}",
        );
        let p = mock.invocation().project().unwrap();
        let files = vec!["/project/app/src/main/java/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.java".to_owned()];
        mock.add_file("app/target/classes/org/dromara/oaV2/service/templateConstruction/impl/TemplateConstructionServiceImpl.class", "old");
        assert!(!verify_outputs(&p, "app", &files), "只有旧目录路径 class 时不能算产出成功");
        mock.add_file("app/target/classes/org/dromara/system/service/impl/TemplateConstructionServiceImpl.class", "new");
        assert!(verify_outputs(&p, "app", &files), "声明路径 class 存在才算成功");
    }

    #[test]
    fn nested_types_include_inner_local_and_record_but_ignore_strings_and_class_literals() {
        let source = r#"
            // class Commented { class Fake {} }
            package com.acme;
            public class Outer<T extends Number> {
                String s = "class InString { }";
                char c = '.';
                class Inner { interface Deep {} }
                void run() {
                    class Local {}
                    Runnable r = new Runnable() { public void run() {} };
                    int x = Outer.class.hashCode();
                }
            }
            record Point(int x) {}
            enum Kind { A, B }
            @interface Marker {}
        "#;
        let rels = declared_class_rels("app/target/classes", "com/acme/Outer.java", source);
        for expected in [
            "app/target/classes/com/acme/Outer.class",
            "app/target/classes/com/acme/Outer$Inner.class",
            "app/target/classes/com/acme/Outer$Inner$Deep.class",
            "app/target/classes/com/acme/Outer$Local.class",
            "app/target/classes/com/acme/Point.class",
            "app/target/classes/com/acme/Kind.class",
            "app/target/classes/com/acme/Marker.class",
        ] {
            assert!(rels.iter().any(|r| r == expected), "缺少候选 {expected}，实际 {rels:?}");
        }
        assert!(!rels.iter().any(|r| r.contains("Fake") || r.contains("InString") || r.contains("Commented")), "{rels:?}");
        assert_eq!(rels.iter().filter(|r| r.ends_with("/Outer.class")).count(), 1);
    }

    #[test]
    fn uncertain_package_falls_back_to_primary_candidate_only() {
        let rels = declared_class_rels("app/target/classes", "com/acme/Outer.java", "class Outer { class Inner {} }");
        assert_eq!(rels, vec!["app/target/classes/Outer.class", "app/target/classes/Outer$Inner.class"]);
        let none = declared_class_rels("app/target/classes", "com/acme/Outer.java", "package broken");
        assert!(none.is_empty());
    }

    #[test]
    fn prepare_writes_argfile_without_running_processes_and_verifies_after() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file(".echo-agent/deps.cp", "/deps/lib.jar");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; public class App { int x = 1; }");
        let p = mock.invocation().project().unwrap();
        let c = crate::tests::config();
        let files = vec!["/project/app/src/main/java/demo/App.java".to_owned()];
        let prepared = prepare(&p, "/project", &c, &files, "/deps/lib.jar").unwrap();
        assert_eq!(prepared.module, "app");
        let text = p.read_file(exploded::JAVAC_FILE).unwrap();
        assert!(text.contains("-cp\n/project/app/target/classes:/deps/lib.jar\n"), "{text}");
        assert!(text.contains("/project/app/src/main/java/demo/App.java"), "{text}");
        for expected in JAVAC_JVM_ARGS {
            assert!(prepared.args.iter().any(|arg| arg == expected), "缺少低启动参数 {expected}: {:?}", prepared.args);
        }
        assert!(!prepared.args.iter().any(|arg| arg == "-proc:none"), "不能关闭注解处理: {:?}", prepared.args);
        assert!(mock.process_runs().is_empty(), "准备阶段不能同步执行 mvn/javac");
        mock.add_file("app/target/classes/demo/App.class", "cafe");
        assert!(verify_prepared(&p, &prepared));
    }

    #[test]
    fn prepare_caches_classpath_and_release_until_config_deps_or_pom_invalidation() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.add_project("/project");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId><maven.compiler.source>8</maven.compiler.source></project>");
        mock.add_file(".echo-agent/deps.cp", "/deps/a.jar");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; public class App {}");
        let p = mock.invocation().project().unwrap();
        let c = crate::tests::config();
        let files = vec!["/project/app/src/main/java/demo/App.java".to_owned()];
        let first = prepare(&p, "/project", &c, &files, "/deps/a.jar").unwrap();
        assert!(p.read_file(&first.argfile).unwrap().contains("-source\n8\n"));
        assert!(p.read_file(&first.argfile).unwrap().contains("/deps/a.jar"));

        // POM 改动后未显式失效前复用缓存（热路径不再重复读取 POM 生成 classpath）。
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId><maven.compiler.source>17</maven.compiler.source></project>");
        let cached = prepare(&p, "/project", &c, &files, "/deps/a.jar").unwrap();
        assert!(p.read_file(&cached.argfile).unwrap().contains("-source\n8\n"), "缓存命中不应重读 POM");

        // 显式失效（POM 事件/依赖重生成）后重新读取 POM 和 release。
        invalidate("/project");
        let fresh = prepare(&p, "/project", &c, &files, "/deps/a.jar").unwrap();
        assert!(p.read_file(&fresh.argfile).unwrap().contains("-source\n17\n"), "失效后应读取新 release");

        // 依赖缓存内容变化自动使缓存失效。
        let changed_deps = prepare(&p, "/project", &c, &files, "/deps/b.jar").unwrap();
        let text = p.read_file(&changed_deps.argfile).unwrap();
        assert!(text.contains("/deps/b.jar") && !text.contains("/deps/a.jar"), "{text}");

        // 项目配置变化自动使缓存失效。
        let mut other = crate::tests::config();
        other.compile_args.push("-Pprod".into());
        let _ = prepare(&p, "/project", &other, &files, "/deps/b.jar").unwrap();
        assert!(cached_classpath("/project", &c, "/deps/b.jar").is_none(), "配置变化后旧缓存键不再命中");
        invalidate("/project");
        assert!(cached_classpath("/project", &c, "/deps/b.jar").is_none());
    }

    #[test]
    fn prepare_uses_absolute_d_and_quotes_paths_with_spaces_and_mixed_case() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        let root = "C:/Project Space/Demo";
        mock.set_project_root(Some(root));
        mock.add_project(root);
        mock.add_file("ruoyi-modules/ruoyi-oaV2/pom.xml", "<project><artifactId>oa</artifactId></project>");
        mock.add_file(".echo-agent/deps.cp", "D:/deps/lib.jar");
        let source_abs = "C:/PROJECT SPACE/DEMO/RUOYI-MODULES/RUOYI-OAV2/src/main/java/demo/App.java";
        mock.add_file(source_abs, "package demo; public class App {}");
        let mut c = crate::tests::config();
        c.pom = "ruoyi-modules/ruoyi-oaV2/pom.xml".into();
        c.modules = vec![Module {
            path: "ruoyi-modules/ruoyi-oaV2".into(),
            enabled: true,
            classes: vec!["target/classes".into()],
            resources: vec!["src/main/resources".into()],
            rebel_file: "src/main/resources/rebel.xml".into(),
        }];
        let p = mock.invocation().project().unwrap();
        let files = vec![source_abs.to_owned()];
        let prepared = prepare(&p, root, &c, &files, "D:/deps/lib.jar").unwrap();
        assert_eq!(prepared.module, "ruoyi-modules/ruoyi-oaV2");
        let text = p.read_file(exploded::JAVAC_FILE).unwrap();
        assert!(text.contains("-d\n\"C:/Project Space/Demo/ruoyi-modules/ruoyi-oaV2/target/classes\"\n"), "{text}");
        assert!(text.contains("-cp\n\""), "classpath 含空格时整项必须被引用: {text}");
        assert!(text.contains(&format!("\"{source_abs}\"\n")), "源码绝对路径必须按原拼写引用: {text}");
        assert!(!text.contains("-d\nruoyi-modules/"), "不能写相对 -d（会落到插件数据目录）: {text}");
        assert_eq!(prepared.baseline.len(), 1);
        assert_eq!(prepared.baseline[0].class, "ruoyi-modules/ruoyi-oaV2/target/classes/demo/App.class");
        assert!(!prepared.baseline[0].existed);
    }

    #[test]
    fn verify_prepared_rejects_untouched_old_class_but_accepts_rewritten_same_bytes() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        mock.add_project("/project");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file(".echo-agent/deps.cp", "/deps/lib.jar");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; public class App { int x = 1; }");
        mock.add_file("app/target/classes/demo/App.class", "same-bytes");
        set_test_modified("app/target/classes/demo/App.class", Some(100));
        let p = mock.invocation().project().unwrap();
        let c = crate::tests::config();
        let files = vec!["/project/app/src/main/java/demo/App.java".to_owned()];
        let prepared = prepare(&p, "/project", &c, &files, "/deps/lib.jar").unwrap();
        assert_eq!(prepared.baseline[0].modified, Some(100));
        // 旧 class 存在但修改时间未推进：不能认作本轮编译成功。
        assert!(!verify_prepared(&p, &prepared), "未更新的旧 class 不能通过校验");
        // 相同字节被重新写出，时间戳推进：必须按更新成功处理，不能按内容相同误判失败。
        set_test_modified("app/target/classes/demo/App.class", Some(101));
        assert!(verify_prepared(&p, &prepared), "相同字节但重写更新的目标 class 应成功");
        // 目标 class 缺失时失败。
        set_test_modified("app/target/classes/demo/App.class", Some(101));
        let missing_files = vec!["/project/app/src/main/java/demo/Missing.java".to_owned()];
        mock.add_file("app/src/main/java/demo/Missing.java", "package demo; public class Missing {}");
        assert!(!verify_outputs_with_baseline(&p, "app", &missing_files, &[]));
    }

    #[test]
    fn verify_prepared_same_second_same_length_change_passes_and_unchanged_fails() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        mock.add_project("/project");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file(".echo-agent/deps.cp", "/deps/lib.jar");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; public class App { int x = 1; }");
        let class_rel = "app/target/classes/demo/App.class";
        mock.add_file(class_rel, "same-bytes");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        set_test_modified(class_rel, Some(now));
        let p = mock.invocation().project().unwrap();
        let c = crate::tests::config();
        let files = vec!["/project/app/src/main/java/demo/App.java".to_owned()];
        let prepared = prepare(&p, "/project", &c, &files, "/deps/lib.jar").unwrap();
        assert_eq!(prepared.baseline[0].modified, Some(now));
        assert!(prepared.baseline[0].content.is_some(), "同秒重写风险必须捕获编译前内容指纹");
        // 同秒内容未变：不得误报成功。
        assert!(!verify_prepared(&p, &prepared), "同秒未变的目标 class 不能通过校验");
        // 同秒且同长度但内容变化：必须识别为本轮已更新。
        mock.add_file(class_rel, "diff-bytes");
        assert!(verify_prepared(&p, &prepared), "同秒同长度内容变化应通过校验");
    }

    #[test]
    fn verify_prepared_without_timestamp_uses_content_evidence_and_keeps_legacy_compat() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_project_root(Some("/project"));
        mock.add_project("/project");
        mock.add_file("app/pom.xml", "<project><artifactId>app</artifactId></project>");
        mock.add_file(".echo-agent/deps.cp", "/deps/lib.jar");
        mock.add_file("app/src/main/java/demo/App.java", "package demo; public class App { int x = 1; }");
        let class_rel = "app/target/classes/demo/App.class";
        mock.add_file(class_rel, "same-bytes");
        set_test_modified(class_rel, None);
        let p = mock.invocation().project().unwrap();
        let c = crate::tests::config();
        let files = vec!["/project/app/src/main/java/demo/App.java".to_owned()];
        let prepared = prepare(&p, "/project", &c, &files, "/deps/lib.jar").unwrap();
        assert_eq!(prepared.baseline[0].modified, None);
        assert!(prepared.baseline[0].content.is_some(), "无时间戳时必须捕获编译前内容指纹");
        // 无时间且内容未变：无更新证据，不得误报成功。
        assert!(!verify_prepared(&p, &prepared), "无时间且未变的目标 class 不能通过校验");
        mock.add_file(class_rel, "diff-bytes");
        assert!(verify_prepared(&p, &prepared), "无时间但同长度内容变化应通过校验");
        // 旧持久化基线（无内容指纹）在无时间戳时不能凭空视为更新。
        let mut legacy = prepared.baseline[0].clone();
        legacy.content = None;
        mock.add_file(class_rel, "same-bytes");
        assert!(!target_updated_since(&p, class_rel, std::slice::from_ref(&legacy)));
        // 无基线条目保留原存在性兼容。
        assert!(target_updated_since(&p, class_rel, &[]), "无旧基线时必须保留存在性兼容");
    }
}
