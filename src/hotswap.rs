//! HotSwapAgent 2.x integration (JBR + enhanced class redefinition).
//!
//! JVM 启动时用 external 模式挂载 HotswapAgent，并把启用模块的 target/classes 作为
//! extraClasspath 放到应用类路径最前面；HotSwapAgent 的 autoHotswap 监听这些目录里的
//! .class 变化，直接调用 Instrumentation.redefineClasses，无需 JRebel 或调试连接。
use super::*;

/// 生成在项目目录下的 agent 配置文件（HotSwapAgent 通过 propertiesFilePath 读取）。
pub(super) const CONFIG_FILE: &str = ".hotswap-agent/hotswap-agent.properties";
/// 动态 Run 配置的程序名。宿主只会启动在授权账本里登记过二进制的 process:<program>，
/// 因此不能把 JBR java.exe 的绝对路径直接写进 program；这里用固定名字，
/// 由授权里的 process:hotswap-java → JBR java.exe 绑定负责解析到真正的可执行文件。
pub(super) const PROGRAM: &str = "hotswap-java";
const LOG_FILE: &str = ".hotswap-agent/hotswap-agent.log";

fn normalized(path: &str) -> String {
    path.trim().replace('\\', "/")
}

fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || (path.as_bytes().get(1) == Some(&b':') && path.as_bytes().get(2) == Some(&b'/'))
}

fn has_unsafe(text: &str) -> bool {
    text.contains('"') || text.chars().any(char::is_control)
}

/// JBR 的 java 可执行文件（设置 hotswapJbr）。必须是带 DCEVM 的 JetBrains Runtime，
/// 普通 JDK 不支持 -XX:+AllowEnhancedClassRedefinition。
pub(super) fn java_program() -> Result<String, Error> {
    let java = normalized(&host::setting_string("hotswapJbr").unwrap_or_default());
    let lower = java.to_ascii_lowercase();
    if !is_absolute(&java) || has_unsafe(&java) || !(lower.ends_with("/bin/java.exe") || lower.ends_with("/bin/java")) {
        return Err("请在 Settings > Plugins > Echo Hot Reload 设置 hotswapJbr 为 JBR 17 的 java.exe 绝对路径，例如 C:/jbr-17/bin/java.exe".into());
    }
    Ok(java)
}

/// 从 `<jbr>/bin/java.exe` 推出 `<jbr>`。
fn jbr_home(java: &str) -> Result<String, Error> {
    java.rsplit_once("/bin/").map(|(home, _)| home.to_owned()).filter(|home| !home.is_empty())
        .ok_or_else(|| "hotswapJbr 必须位于 JBR 安装目录的 bin 下".into())
}

/// Maven 安装目录（含 bin/m2.conf 与 boot/plexus-classworlds-*.jar）。仅 maven-boot 启动需要。
pub(super) fn maven_home() -> Result<String, Error> {
    let home = normalized(&host::setting_string("hotswapMavenHome").unwrap_or_default());
    if !is_absolute(&home) || has_unsafe(&home) {
        return Err("请在 Settings > Plugins > Echo Hot Reload 设置 hotswapMavenHome 为 Maven 安装目录的绝对路径，例如 D:/dev/apache-maven-3.9.4（目录下应有 bin/m2.conf 和 boot/plexus-classworlds-*.jar）".into());
    }
    Ok(home)
}

/// 把 Maven 命令行包装成「JBR java 直接运行 Maven classworlds 启动器」的参数。
/// 不依赖 JAVA_HOME 环境变量（Windows 上 Maven 的 mvn.cmd 会优先用它，且宿主不允许
/// 动态 Run 配置覆盖继承的同名环境变量）：Maven 自身运行在 JBR 上，它 fork 的
/// Spring Boot 进程沿用同一个 java.home，因此也能接受 -XX:+AllowEnhancedClassRedefinition。
pub(super) fn maven_launcher(root: &str, maven_args: Vec<String>) -> Result<Vec<String>, Error> {
    let home = maven_home()?;
    let project_root = root.replace('\\', "/");
    // classpath 用 Java 启动器自己支持的目录通配符，避免依赖 plexus-classworlds 的具体版本号。
    let mut args = vec![
        format!("-Dclassworlds.conf={home}/bin/m2.conf"),
        format!("-Dmaven.home={home}"),
        format!("-Dmaven.multiModuleProjectDirectory={project_root}"),
        "-cp".into(),
        format!("{home}/boot/*"),
        "org.codehaus.plexus.classworlds.launcher.Launcher".into(),
    ];
    args.extend(maven_args);
    Ok(args)
}

/// HotswapAgent JAR 路径：优先设置 hotswapJar，留空时用 JBR 自带的 lib/hotswap/hotswap-agent.jar。
pub(super) fn agent_jar(java: &str) -> Result<String, Error> {
    let configured = normalized(&host::setting_string("hotswapJar").unwrap_or_default());
    let jar = if configured.is_empty() { format!("{}/lib/hotswap/hotswap-agent.jar", jbr_home(java)?) } else { configured };
    if !is_absolute(&jar) || !jar.to_ascii_lowercase().ends_with(".jar") || jar.contains(['"', '=']) || jar.chars().any(char::is_control) {
        return Err("请在 Settings > Plugins > Echo Hot Reload 设置 hotswapJar 为 HotswapAgent JAR 的绝对路径（留空则用 JBR 自带的 lib/hotswap/hotswap-agent.jar）".into());
    }
    Ok(jar)
}

/// hotswap 引擎的 JVM 前缀参数。调用前 properties 文件必须已经生成或即将生成。
pub(super) fn jvm_args(root: &str, _c: &Config) -> Result<Vec<String>, Error> {
    let java = java_program()?;
    let jar = agent_jar(&java)?;
    let props = join(&root.replace('\\', "/"), CONFIG_FILE);
    Ok(vec![
        "-XX:+AllowEnhancedClassRedefinition".into(),
        "-XX:HotswapAgent=external".into(),
        // external 模式：jar 通过 -javaagent 显式加载，配置走独立 properties 文件。
        format!("-javaagent:{jar}=propertiesFilePath={props}"),
    ])
}

pub(super) fn generate(p: &Project, c: &Config) -> Result<(), Error> {
    let root = p.root()?.replace('\\', "/");
    let java = java_program()?;
    agent_jar(&java)?;
    // maven-boot 的启动参数依赖 Maven 安装目录；初始化时就校验，避免保存成功但运行配置为空。
    if c.launch == "maven-boot" { maven_home()?; }
    let mut roots = std::collections::BTreeSet::new();
    for module in c.modules.iter().filter(|m| m.enabled) {
        for output in &module.classes {
            roots.insert(join(&join(&root, &relative(&module.path)?), &relative(output)?));
        }
    }
    let roots = roots.into_iter().collect::<Vec<_>>();
    // HotSwapAgent 用 , ; 分隔多个目录，所以先逐个检查路径本身是否含分隔符，再拼接；
    // 以前先 join(",") 再检查，多模块必然误报「模块路径不能包含分号或逗号」。
    if roots.iter().any(|r| r.contains([';', ','])) {
        return Err("模块路径不能包含分号或逗号：HotSwapAgent 用它们分隔 extraClasspath".into());
    }
    let extra = roots.join(",");
    let mut content = String::from("# HotswapAgent 2.x: UTF-8 class output directories loaded before the application classpath.\n");
    content.push_str("# Restart the service after changing module mappings. Generated by Echo Hot Reload.\n");
    content.push_str("autoHotswap=true\nLOGGER=info\n");
    content.push_str(&format!("extraClasspath={extra}\n"));
    content.push_str(&format!("LOGFILE={root}/{LOG_FILE}\nLOGFILE.append=true\n"));
    // 先把所有要写的内容准备好，任何校验失败都不落文件。
    write_backed_up(p, CONFIG_FILE, &content)?;
    Ok(())
}

/// 「查看重载记录」：HotSwapAgent 的日志由 LOGFILE 写到项目 .hotswap-agent 目录，这里展示最后几行。
pub(super) fn status(p: &Project) -> Result<String, Error> {
    if !p.exists(LOG_FILE)? {
        return Ok("尚无 HotSwapAgent 日志。请先用 Echo Hot Reload: Hotswap 启动服务，类重载记录会写入 .hotswap-agent/hotswap-agent.log。".into());
    }
    let text = p.read_file(LOG_FILE)?;
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(12);
    Ok(format!("HotSwapAgent 日志（最后 {} 行）：\n{}", lines.len() - start, lines[start..].join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn hotswap_config() -> Config {
        let mut c = crate::tests::config();
        c.engine = "hotswap".into();
        c
    }

    #[test]
    fn hotswap_generates_properties_and_launch_flags() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        mock.set_setting("hotswapJbr", "\"C:/Program Files/jbr-17/bin/java.exe\"");
        mock.set_setting("hotswapMavenHome", "\"D:/dev/apache-maven-3.9.4\"");
        let p = mock.invocation().project().unwrap();
        let c = hotswap_config();
        generate(&p, &c).unwrap();
        let props = p.read_file(CONFIG_FILE).unwrap();
        assert!(props.contains("autoHotswap=true\n"), "{props}");
        assert!(props.contains("extraClasspath=/project/app/target/classes\n"), "{props}");
        // 默认使用 JBR 自带的 agent jar。
        let flags = global_agent("/project", &c).unwrap();
        assert_eq!(flags[0], "-XX:+AllowEnhancedClassRedefinition");
        assert_eq!(flags[1], "-XX:HotswapAgent=external");
        assert_eq!(flags[2], "-javaagent:C:/Program Files/jbr-17/lib/hotswap/hotswap-agent.jar=propertiesFilePath=/project/.hotswap-agent/hotswap-agent.properties");
        // maven-boot：固定程序名 hotswap-java，由授权的 JBR java.exe 直接运行 Maven 启动器。
        // 不使用 run config 的 env：宿主会拒绝覆盖继承环境里已有的 JAVA_HOME。
        let entries = configs("/project", &c, &flags).unwrap();
        assert_eq!(entries[0].program, PROGRAM);
        assert_eq!(entries[0].program, "hotswap-java");
        assert_eq!(entries[0].name, "Echo Hot Reload: Hotswap");
        assert_eq!(&entries[0].args[..6], &[
            "-Dclassworlds.conf=D:/dev/apache-maven-3.9.4/bin/m2.conf".to_string(),
            "-Dmaven.home=D:/dev/apache-maven-3.9.4".to_string(),
            "-Dmaven.multiModuleProjectDirectory=/project".to_string(),
            "-cp".to_string(),
            "D:/dev/apache-maven-3.9.4/boot/*".to_string(),
            "org.codehaus.plexus.classworlds.launcher.Launcher".to_string(),
        ][..], "{:?}", entries[0].args);
        let jvm_arg = entries[0].args.iter().find(|a| a.starts_with("-Dspring-boot.run.jvmArguments=")).unwrap();
        assert!(jvm_arg.starts_with("-Dspring-boot.run.jvmArguments=\"-XX:+AllowEnhancedClassRedefinition\" \"-XX:HotswapAgent=external\" \"-javaagent:"), "{jvm_arg}");
        assert!(entries[1].args.iter().all(|a| !a.contains("HotswapAgent")));
        assert!(!p.exists(".hotswap-agent/mvn-hotswap.cmd").unwrap());
        // 多模块：每个启用模块的 classes 用逗号拼进 extraClasspath，不能被误判为非法字符。
        let mut multi = hotswap_config();
        let mut second = multi.modules[0].clone();
        second.path = "common".into();
        second.classes = vec!["target/classes".into()];
        multi.modules[0].enabled = true;
        second.enabled = true;
        multi.modules.push(second);
        generate(&p, &multi).unwrap();
        let props = p.read_file(CONFIG_FILE).unwrap();
        assert!(props.contains("extraClasspath=/project/app/target/classes,/project/common/target/classes\n"), "{props}");
        // 路径本身含逗号仍然拒绝。
        let mut bad = hotswap_config();
        bad.modules[0].path = "app,evil".into();
        assert!(generate(&p, &bad).is_err());
        // 直接 java：用 JBR 的 java.exe，参数里带 agent 参数再跟项目参数。
        let mut direct = hotswap_config();
        direct.launch = "java".into();
        direct.java_args = vec!["-cp".into(), "app/target/classes".into(), "demo.App".into()];
        let direct_entries = configs("/project", &direct, &flags).unwrap();
        assert_eq!(direct_entries[0].program, "hotswap-java");
        assert_eq!(&direct_entries[0].args[..3], &flags[..]);
        assert_eq!(&direct_entries[0].args[3..], &["-cp".to_string(), "app/target/classes".to_string(), "demo.App".to_string()][..]);
    }

    #[test]
    fn hotswap_requires_jbr_and_custom_jar_is_respected() {
        let mock = MockHost::install().with_capabilities(&["project.read", "project.write", "storage"]);
        let p = mock.invocation().project().unwrap();
        let c = hotswap_config();
        // 未设置 hotswapJbr：明确报错，不会回落到普通 java。
        assert!(generate(&p, &c).is_err());
        assert!(!p.exists(CONFIG_FILE).unwrap());
        mock.set_setting("hotswapJbr", "\"D:/dev/jbr/bin/java.exe\"");
        // maven-boot 缺少 Maven 安装目录时同样在写文件前失败，避免生成空的运行配置。
        assert!(generate(&p, &c).is_err());
        assert!(!p.exists(CONFIG_FILE).unwrap());
        assert!(configs("/project", &hotswap_config(), &[]).is_err());
        mock.set_setting("hotswapMavenHome", "\"relative/maven\"");
        assert!(generate(&p, &c).is_err());
        mock.set_setting("hotswapMavenHome", "\"D:/dev/apache-maven-3.9.4\"");
        // 无效的 JAR 路径在写文件前就失败。
        mock.set_setting("hotswapJar", "\"relative/agent.jar\"");
        assert!(generate(&p, &c).is_err());
        assert!(!p.exists(CONFIG_FILE).unwrap());
        mock.set_setting("hotswapJar", "\"D:/dev/hotswap/hotswap-agent-2.0.5.jar\"");
        generate(&p, &c).unwrap();
        let flags = global_agent("/project", &c).unwrap();
        assert!(flags[2].starts_with("-javaagent:D:/dev/hotswap/hotswap-agent-2.0.5.jar=propertiesFilePath=/project/.hotswap-agent/"));
        // 直接 java 启动不需要 Maven 安装目录。
        mock.set_setting("hotswapMavenHome", "\"\"");
        let mut direct = hotswap_config();
        direct.launch = "java".into();
        generate(&p, &direct).unwrap();
        // JRebel 旧配置保持原样：仍走 agentLibrary。
        mock.set_setting("agentLibrary", "\"C:/JRebel/lib/jrebel64.dll\"");
        let legacy = global_agent("/project", &crate::tests::config()).unwrap();
        assert_eq!(legacy, vec!["-agentpath:C:/JRebel/lib/jrebel64.dll".to_string()]);
    }
}
