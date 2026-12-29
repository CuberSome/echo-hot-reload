## 0.15.0 启动性能五项优化与纠偏（2026-12-21）

### 已验证（实际执行命令与输出）

- 纠偏前改动备份：`target/backup-before-0.15.0-correction-20261221-172421/`（`status.txt`、`worktree.diff` 与修改前文件副本）；未提交、未触碰 IDE 与用户项目。
- `cargo test --locked`：**172 passed, 0 failed**（新增完整 Maven 坐标匹配、同名不同 group/version 保留、未知坐标保留、Windows 路径与大小写、reactor classes 优先、嵌套模块 `-pl ... -am`、依赖模块 POM 指纹失效、空/丢失依赖输出不写缓存，以及 env 驱动真实 `build_classpath`/`write_exploded_argfile` fixture 测试）。
- `exploded.rs`：本地模块坐标从模块 POM（含 parent 继承）读取 groupId/artifactId/version；jar 仅匹配完整仓库路径 `.../<groupId路径>/<artifactId>/<version>/<artifactId>-<version>.jar` 时由 classes 替换，同名不同 group/version 或坐标未知的依赖保留原始；依赖缓存指纹覆盖启动模块、父 POM、配置模块及根 reactor 依赖模块 POM 链与 profile/JDK/配置。
- `build.ps1`：旧 `dist` 先完整备份；优先原地更新，旧 `dist/echo-agent.jar` 被占用无法覆盖时尝试整体移走旧 `dist` 目录并重建；两者都失败则恢复旧 `dist` 并退出 1，不再用旧 dist Agent 冒充新构建。锁定测试：严格占锁（不允许重命名）时 `exit=1` 且旧 `dist` 哈希不变；可重命名占用时重建 `exit=0` 且旧哈希保存在 `target/build-dist-moved-*`。构建末尾校验 wasm 内嵌 Agent 字节、安装包内 `dist`、工作区 `dist` 与 `release/echo-agent-0.15.0.jar` 哈希完全一致；未删除任何历史 release 产物。
- 真实临时多模块 Maven + Rust 启动参数：`tests/startup-perf-015.ps1`（Maven 3.9.4 / Java 17.0.12 / Windows 11；非 IDE 内实测）：
  - 冷启动后台依赖（`mvn -q -o -f pom.xml -pl app -am -DskipTests compile dependency:build-classpath -Dmdep.outputFile=target/echo-deps.cp -DincludeScope=runtime`）：**2476 ms**
  - 启动参数由 Rust `exploded::build_classpath` + `write_exploded_argfile` 经 `ECHO_EXPLODED_FIXTURE` 单元测试读取真实 Maven fixture 生成；暖启动真实 `java @runtime.argfile` 3 次：best **76 ms**（98 / 94 / 76 ms）
  - 运行输出 `APP=v1 XML=<v>1</v>`，`GREETER_SRC` 指向 `common/target/classes/`，`UNRELATED=missing`；argfile 含 app/common classes、不含 unrelated、`common-1.0.jar` 已替换；打包数 0、超时 0、失败命令 0；`sha256(runtime.argfile)=c986ef384901680b41e5068f4506ffd20bfed1f9fcc878d0b02a87f0ab2e9d68`（报告 `target/startup-perf-015-report/report.md`）。不再用拷贝 XML 后重启 JVM 冒充资源热更新。
- MockHost 单元测试（非真实 IDE）回调耗时：`cold_click_feedback_ms=0`（断言 <200ms）、`warm_prepare_ms=0`（断言 <500ms）；真实 IDE 的 1200ms 保存防抖不计入独立耗时。
- `tests/bench011/run-bench011.ps1 -Rounds 3`：用最终包解出的 `dist/echo-agent.jar` 运行真实同进程 JDI `redefineClasses` 与 Spring Boot/MyBatis/H2 HTTP 刷新，状态 **passed**；各轮 PID/factory/configuration 不变，方法体与两类 Mapper XML 每轮值均变化；详细耗时、JAR 哈希与未测项见 `target/acceptance-015.md` 与 `target/bench011/report.md`。

### 产物哈希（sha256）

- 最终交付哈希以 `target/acceptance-015.md` 记录为准（JAR 条目元数据时间导致每次重建哈希可能变化）；本次交付包内 `dist/echo-agent.jar` 与 `release/echo-agent-0.15.0.jar` 相同，`dist/plugin.wasm` 内嵌同一 Agent 字节。

### 已知限制 / 未验证

- **未在真实 OpenIDEA 中安装 0.15.0 并做 GUI 点击、宿主运行配置缓存刷新与真实 IDE 首启联调**；点击反馈 200ms / 暖准备 500ms 是 MockHost 单元测试结果，真实 Maven/Java `@argfile` 是脚本结果，两者不能冒充真实 IDE 实测。
- MockHost 不执行真实子进程；`deps`/`javac` 运行配置的宿主启动与 `RunStarted/RunExited` 只通过 MockHost 事件模拟验证，真实宿主直接运行缓存配置的行为需安装后复核。
- bench011 是独立临时 JVM + 真实 Spring Boot/MyBatis/H2 + HTTP，不是 IDE 端到端基准；IDE 1200ms 保存防抖与编译触发链路未测，MyBatis 纯 XML 解析耗时、Agent 扫描模式方法重载、复杂映射/重启耗时未测。
- 依赖缓存指纹覆盖启动模块、启动/父/配置模块及根 reactor 模块 POM、profile、JDK 与相关配置，不递归解析外部 Maven 传递依赖 POM；外部依赖变更仍以后台 Maven 重新生成或工具链报错为准。
- 后台 `deps` 配置使用 `compile dependency:build-classpath`（启动模块 `-pl ... -am`）以解析 reactor 内本地模块依赖，会同时编译启动模块及其上游模块；不会编译无关模块。
- `repair` 显式修复入口仍会按配置模块做诊断扫描以确定异常模块；运行/编译回调、保存事件与快速编译热路径已移除全仓扫描与同步 Maven/javac。

## 0.5.12 多模块 extraClasspath 误报修复（2026-12-17）

### 现象与根因
- 0.5.11 后点「初始化项目」，红条提示「模块路径不能包含分号或逗号：HotSwapAgent 用它们分隔 extraClasspath」。
- 根因：`src/hotswap.rs` 的 `generate()` 先把所有启用模块的 `classes` 目录 `join(",")` 成 `extra`，随后才判断 `extra.contains([';', ','])`——只要启用两个及以上模块就必然包含用于拼接的逗号，永远报错。单模块测试没覆盖到这个分支。

### 改动
- `src/hotswap.rs`：改为先对 `roots` 逐个检查是否含 `;` 或 `,`，通过后再 `join(",")`。
- `hotswap_generates_properties_and_launch_flags` 增加断言：两模块生成 `extraClasspath=/project/app/target/classes,/project/common/target/classes`；模块路径本身含逗号仍报错。
- 版本 0.5.11 → 0.5.12（`Cargo.toml`、`plugin.toml`、`README.md`）。

### 已验证
- `cargo test`：**26 项通过，0 失败**；release wasm 编译通过；`release/echo-jrebel-0.5.12.oiplugin`（195,427 字节）已生成。
- 覆盖安装到 `plugins\local.jrebel-integration\0.5.9\`（wasm sha256 `5477dffa…` 与发布包一致），重启 OpenIDEA（新进程 42588）：`grants.json` 版本 `0.5.12`；components 16:02:19 生成新 cwasm `2bac7653…`；重启后日志无新增 WARN/ERROR。

## 0.5.11 引擎选择在旧设置缓存下自动回落（2026-12-17）

### 现象与根因
- 0.5.10 覆盖安装后点「初始化项目」，面板已能显示红色提示条，但内容为「当前配置的引擎 echo 尚不可用：请设置 Echo Agent JAR 的绝对路径」。
- 根因：`settings.toml` 并未写 `engine`，但 OpenIDEA 的插件设置架构缓存在 `plugins/.cache/contributions/2d88afc1afe35f9e-*.json`（按 `.package-hash` 前 16 位分目录，15:40:44 旧版 0.5.9 留下），其中 `engine` 默认值仍是 `"echo"`、还带 `options`。只替换文件不改 `.package-hash` 时宿主继续读旧缓存，于是 `host::setting_string("engine")` 返回 `"echo"`，0.5.10 的「显式选择严格报错」逻辑直接失败；另外 `settings.toml` 里只有旧的 `agentLibrary`，没有 `hotswapJbr`。

### 改动
- `src/lib.rs` 的 `new_engine()`：合法引擎首选校验（已配好就用它），不可用时记录原因并继续按 `hotswap → echo → jrebel` 找第一个已配置完整的引擎；全部不可用时报错以前缀带出所选引擎缺什么 + 通用填写指引。不再因缓存默认值 `echo` 而卡死，配置了 `hotswapJbr` 后自动用 hotswap。
- `settings.schema.json`：`engine` 描述同步为新规则。
- 测试 `engine_selection_prefers_configured_engine_and_falls_back_when_unavailable` 覆盖：旧默认 `echo` 未配 → 报 echo 缺 JAR；配了 `hotswapJbr` → 选 hotswap；再配 `echoAgentJar` → 选 echo；留空 → hotswap；hotswap 自定义 JAR 非法 → 回落 jrebel；非法引擎名 → 报无效。
- 版本 0.5.10 → 0.5.11（`Cargo.toml`、`plugin.toml`、`README.md`）。

### 已验证
- `cargo test`：**26 项通过，0 失败**；release wasm 编译通过；`release/echo-jrebel-0.5.11.oiplugin`（194,655 字节）已生成。
- 安装验证：覆盖安装到 `%APPDATA%\ai.l0ng.openidea\plugins\local.jrebel-integration\0.5.9\`（wasm sha256 `e59c6456…` 与 release 包一致）；在 `settings.toml` 的插件项补 `hotswapJbr = D:/dev/jbr-17.0.14/jbr-17.0.14-windows-x64-b1367.22/bin/java.exe`；把按旧包哈希缓存的 27 个 contributions 文件移到 `target/contrib-cache-backup-2d88afc1/` 后重启 OpenIDEA：宿主 15:54:46 重新生成 contributions，settings 架构中 `engine` 默认值已是 `""`、带新描述；`grants.json` 记录版本 `0.5.11`；components 15:54:48 生成新 cwasm `c72b64b5…`；重启后日志无 WARN/ERROR。

## 0.5.10 初始化按钮无响应修复（2026-12-17）

### 现象与根因
- OpenIDEA 0.1.60 中打开项目后 Echo JRebel 面板显示空态，「初始化项目」点击后界面无变化、无任何持久提示。
- 根因：`settings.schema.json` 的 `engine` 默认值为 `"echo"`，宿主 `host::setting` 会返回 schema 默认值，因此新项目配置总落到 `echo` 引擎；用户没有配置 `echoAgentJar` 时 `echo::agent_arg` 立即返回错误，`run_command("setup")` 失败。`Views::handle` 捕获错误后只调用一次 `host::notify(Error, …)`（瞬时通知，不写日志、不写 storage），通知消失后视图仍是原来的空态，所以看起来像按钮没响应。另：即使配置了 `hotswapJbr`，只要用户没有显式改 `engine`，也永远不会选中 hotswap。

### 改动
- `src/lib.rs`：
  - 新增 `engine_ready(engine)` 与 `new_engine() -> Result<String, Error>`：`engine` 设置显式非空时严格校验并使用该引擎（不可用时报出该引擎缺什么，不悄悄降级）；留空时按 `hotswap → echo → jrebel` 顺序选第一个配置完整的引擎；都没配置时返回指向 `hotswapJbr / echoAgentJar / agentLibrary` 的中文提示。`setup` 与 `setup_manual` 改用 `new_engine()?`。
  - 面板反馈持久化：新增 `ui_key / set_ui_message / clear_ui_message / ui_message_banner`，把最近一次面板操作的结果（成功信息或错误文本）以 JSON 存入插件 storage（key `ui:<项目根>`）；`Views::render` 在状态条下方渲染 `.notice`（错误为红框 `.notice.error`，文本做 HTML 转义）；`Views::handle` 统一落盘结果并仍发通知，用户主动取消（`Error::Cancelled`）不覆盖；失败后再点一次仍会看到同一原因，直到某次操作成功。
- `settings.schema.json`：`engine` 默认值改为 `""`（标题「新项目默认引擎（留空自动选择）」），去掉 enum 限制以便留空并给出自动选择规则说明。
- 版本 0.5.9 → 0.5.10（`Cargo.toml`、`plugin.toml`），README 更新。

### 已验证
- `cargo test`：**26 项通过，0 失败**（新增 `engine_auto_selection_skips_unconfigured_engines_and_explicit_choice_is_strict`、`ui_feedback_survives_rerender_and_is_escaped`）。
- `cargo build --release --target wasm32-wasip2` 编译通过，`release/echo-jrebel-0.5.10.oiplugin` 已生成。

## 0.5.9 HotSwapAgent 引擎（2026-12-17）

### 改动
- 新增 `src/hotswap.rs`：`hotswap` 引擎在 Run 配置中注入 `-XX:+AllowEnhancedClassRedefinition`、`-XX:HotswapAgent=external`、`-javaagent:<jar>=propertiesFilePath=<项目>/.hotswap-agent/hotswap-agent.properties`；生成 `.hotswap-agent/hotswap-agent.properties`（`autoHotswap=true`、`LOGGER=info`、`extraClasspath=<各启用模块 target/classes 绝对路径，逗号分隔>`、`LOGFILE=<项目>/.hotswap-agent/hotswap-agent.log`、`LOGFILE.append=true`）；`maven-boot` 模式生成 `.hotswap-agent/mvn-hotswap.cmd`（`set "JAVA_HOME=<JBR>"` + `call mvn %*`）作为 Run 配置的 program，`java` 模式 program 直接用 JBR 的 `java.exe`。
- 新增设置 `hotswapJbr`（必填，JBR 17 `bin/java.exe` 绝对路径）与 `hotswapJar`（留空用 `<JBR>/lib/hotswap/hotswap-agent.jar`）；`engine` 枚举加 `hotswap`；`global_agent` 改为返回 `Vec<String>`。
- 「查看重载记录」对 hotswap 引擎读取 `.hotswap-agent/hotswap-agent.log` 最后 12 行。
- 版本 0.5.8 → 0.5.9。

### 已验证
- `cargo test`：**24 项通过，0 失败**（新增 `hotswap_generates_properties_and_launch_flags`、`hotswap_requires_jbr_and_custom_jar_is_respected`）。
- 本机实测工具链：`D:\dev\jbr-17.0.14\jbr-17.0.14-windows-x64-b1367.22\bin\java.exe`，agent 置于其 `lib\hotswap\hotswap-agent.jar`（HotSwapAgent 2.0.5）。
- 包装脚本实测：`cmd /c "<.hotswap-agent/mvn-hotswap.cmd>" -version` 输出 `Java version: 17.0.14, vendor: JetBrains s.r.o., runtime: D:\dev\jbr-17.0.14\...`，证明 Maven 确已切到 JBR。
- 独立 Java 小工程实测：以插件相同参数启动，日志出现 `Loading Hotswap agent 2.0.5 - unlimited runtime class redefinition`、`Registering directory ...\out`、`Plugin '...HotswapperPlugin' initialized`；改 `return 1 + 1;` 为 `return 1 + 2;` 后用 JDK 17 javac 重编译，约 5 秒内出现 `RELOAD ... Reloading classes [Demo] (autoHotswap)`，程序输出由 `VALUE=2` 变为 `VALUE=3`，未重启进程。

### 仍未验证
- 在 OpenIDEA 内安装 0.5.9 包后，对 `D:\workspace\back\oaV2-server` 与 `D:\workspace\AITravel\Back` 的真实启动与 IDE 内「改源码 → 5 秒自动编译 → 重载」全链路（本轮只做了单元测试与独立 JVM 实验；真实项目启动还需要配置 hotswapJbr 并在 IDE 里授予权限）。

## 0.5.8 javac 路线可用性修复（2026-11-17）

0.5.7 的 javac 路线在真实项目上**一次都不会触发**，全部静默回退 Maven。评审 + 实测定位到三个原因，本版全部修掉。

### 三个根因（都有实测复现）

| 编号 | 现象 | 根因 | 修法 |
|---|---|---|---|
| P0-1 | `yudao-server/target/echo-cp.txt` 不存在 | `-Dmdep.outputFile` 的相对路径以**模块 basedir** 为基准，不是项目根；传 `{module}/target/...` 实际写到 `{module}/{module}/target/...` | 一律写 `target/echo-cp.txt`，读时再拼模块前缀 |
| P0-2 | 生成的文件 0 字节 | `-am` 时 reactor 里每个模块都跑 `build-classpath`；但只有 `module` 那份被读，**根聚合 pom 那份是空的**——所以必须确保读的是 `{module}/target/...` 而不是根目录那份 | 同上，读取路径与 basedir 对齐 |
| P0-3 | javac 报一片 `程序包 xxx 不存在` | `@argfile` 里 `-cp` 的值**不能加双引号**。javac 的 argfile 不是 shell，引号会让整串被当字面路径 | 去掉引号 |
| P1-1 | 编出的字节码版本与 Maven 不一致 | javac 用 JDK 17 默认 target 17，项目是 8 | 从 pom 读 `<java.version>` / `<maven.compiler.source>`，只认纯数字 |
| P1-2 | 改了类不生效 | classpath 顺序是「外部 jar 在前」，命中 `~/.m2` 里旧的 `xxx-SNAPSHOT.jar` | `target/classes` 全部排到 jar 之前 |

### 另一个结构性修正

`-pl <子模块>` 对 `yudao-module-scm-biz` 直接报 `Could not find the selected project in the reactor`——根 pom 按 profile 聚合，子模块根本没进 reactor。所以 classpath **只算一次**：用 `pom` 所在模块（`yudao-server`）跑 `-pl yudao-server -am`，全项目共用，各模块靠 `target/classes` 前缀区分。

### 实测（`D:\workspace\AITravel\Back`）

| 步骤 | 结果 |
|---|---|
| `mvn -o -q dependency:build-classpath -Dmdep.outputFile=target/echo-cp.txt -pl yudao-server -am` | exit=0，**15.68 s**（一次性，之后走缓存），41439 字符 / 385 条目 |
| classpath 拼装（45 个兄弟模块 `target/classes` + 385 jar） | 45268 字符 |
| `java -m jdk.compiler/com.sun.tools.javac.Main @argfile` 编 3 个 `*Controller.java` | **exit=0，2.38 s** |

对照：`mvn -T 1C -pl yudao-server -am -DskipTests compile` = 6.08 s。

### 仍未验证

- IDE 内的实际触发（需要装包 + 改 `.java` + 等 5 秒）
- 多模块同时改动时逐个模块 javac 的总耗时
- classpath 缓存失效：pom 增删依赖后仍用旧 cp，靠 javac 失败自动回退 Maven 兜底
## 0.5.7 javac 文件级增量编译（2026-11-17）

### 动机
0.5.6 的 `-T 1C` 把编译从 11.2 s 压到 6.08 s，但 Maven 每次都要新起 JVM（3~4 s）+ 遍历 52 模块 reactor。实测 `java -m jdk.compiler/com.sun.tools.javac.Main @argfile` 直编 5 个文件只要 1.32 s。

### 实现
新增 `src/fast.rs`：`fast::compile(p, root, c, files) -> Result<bool, Error>`
- `module_of()` 按「最长前缀」把 `.java` 归到 `c.modules` 里 enabled 的模块
- classpath 用 `mvn -o -q dependency:build-classpath -Dmdep.outputFile=...` 生成一次后存 storage（key `cp:{project_key}`），之后复用
- argfile 写到 `{module}/target/echo-javac.txt`，命令行 `java -m jdk.compiler/com.sun.tools.javac.Main @文件`
- 复用已批准的 `process:java` 白名单，不需要新增 `process:javac`（`grants.askOnUse=false` 时白名单外程序会被静默拒绝）
- 任一步失败返回 `Ok(false)`，调用方回退 Maven，行为不比之前差

`auto.rs` 改动：
- `State` 新增 `pending: BTreeSet<String>`；只有 `.java` 改动进 `pending`，资源文件仍交给 Maven
- 5 秒防抖到点先试 javac，成功则 `pending.clear()` 并通知「✅ 热编译成功」，失败照旧 `start_run("compile")`
- `reset()` 先 `fast::clear(root)` 再删 storage

### 实测
| 方式 | 耗时 |
|---|---|
| `mvn -T 1C -pl yudao-server -am -DskipTests compile` | 6.08 s |
| `java -m jdk.compiler/... @argfile`（5 个 .java） | **1.32 / 1.44 s** |
| `javac.exe @argfile` | 1.85 s |

classpath 生成（每模块一次性）3.85 s；SCM 模块 classpath 25,246 字符。

### 验证
`cargo test` → 22 passed / 0 failed（新增 `fast::tests::module_lookup_picks_longest_prefix_and_ignores_unselected`、`fast::tests::cache_is_per_project`）。

### 仍未验证
- 真实 IDE 内 5 秒防抖到点后 javac 是否真的接管（需装 0.5.7 后改一个 `.java` 观察面板通知）
- 首次编译某模块会先用 3.85 s 生成 classpath，第二次起才是 1.3 s
- 多模块同时改动时按模块串行 javac，未做并行
## 0.5.6 编译加 -T 1C（2026-11-17）

背景：用户问「是不是只编译改动的文件」。实测 mvn -pl yudao-server -am -DskipTests compile 在 52 模块项目上耗时 11.2 s，其中绝大部分是 reactor 遍历开销，不是 javac。

改动：src/lib.rs 两处 compile_args 加 -T 1C（setup_manual 的 maven 分支、setup 的 maven 分支）。gradle 分支不加，Gradle 没有等价参数。

实测（JAVA_HOME=D:\dev\Jdk17，同一项目连续两次）：

| 命令 | 耗时 |
|---|---|
| -pl yudao-server -am -DskipTests compile | 11.2 s |
| 加 -T 1C（首次） | 6.64 s |
| 加 -T 1C（第二次） | 5.88 s |

已存项目的 compile_args 存在插件 storage 里，不会被新默认值覆盖，需手工改一次（本机已改为 -T 1C -pl yudao-server -am -DskipTests compile）。

仍不是文件级：IDEA 用进程内编译器只编单个 .java；本插件每次都新起 Maven JVM（约 3~4 s 固定开销）+ 52 模块 reactor 遍历。

-am 不能去掉，否则改公共模块后下游 	arget/classes 不更新，JRebel 热替换不触发。

测试：cargo test 20 passed / 0 failed（新增 	ests::maven_compile_runs_parallel_reactor）。

仍未验证：在 IDE 内实际触发自动编译后的耗时。
## 0.5.5 Spring profile 自动识别（2026-11-17）

- `Config` 新增 `profile` 字段（`#[serde(default)]`），旧存储记录照常读取。
- 新增 `spring_profiles(p, app)`：扫 `{app}/src/main/resources/application*.yaml|*.yml`，从文件名 `application-<name>` 得到全部 profile；读 `application.yaml` 得到 active。
- 新增 `active_profile(text)` / `first_profile(raw)`：逐行扫描，覆盖 `active: pro`、`active: [a, b]`、`active: "pro"`、`active: ` ${X:pro} `、`spring.profiles.active: pro`；不引入 yaml 依赖，不解析连接参数。
- `configs()` 注入规则：`profile` 非空，且 `jvm_args` 中没有 `-Dspring.profiles.active=` 时，插在 agent 参数之后。重复不会发生。
- 单测 `tests::spring_profile_is_read_from_application_yaml` 覆盖 6 种写法；`cargo test` = **19 passed / 0 failed**。
- 实测：`profile = "pro"`、`jvm_args` 只保留 `-Dspring.redis.*` 覆盖，生成的 `app` 命令行为
  `java -agentpath:...jrebel64.dll -Dspring.profiles.active=pro -Dspring.redis.host=127.0.0.1 -Dspring.redis.port=6379 -Dspring.redis.password= -Dspring.redis.database=15 -jar yudao-server/target/yudao-server.jar`。
- 仍未验证：宿主 Run 面板是否按列表顺序选默认项；面板按钮点击是否送达（OpenIDEA 0.1.46 的日志文件为 0 字节，看不到插件输出）。

## 0.5.4 Run 配置列表顺序修正（2026-11-16）

**现象**：点「运行服务」后 Run 面板没有任何启动日志，只有一行 JDK 版本输出，`Process finished with exit code 0`。

**根因（实测）**：Run 面板实际执行的命令行末尾是 `-version`，没有 `-jar`：

```
"D:\dev\Jdk17\bin\java.exe" "-Dstdout.encoding=UTF-8" ... -agentpath:...jrebel64.dll -version
```

这条是 `configurations()` 里 `agent-check` 的探测命令（`args: vec![agent, "-version"]`）。修改前该条目被插在 Run 配置列表**第一位**，而宿主 Run 面板默认选中第一项，因此面板标题显示 `Echo: Check Agent`，点「运行服务」看到的也是这条一秒退出的探测命令。

**改动**：`src/lib.rs` `configurations()` 中先 `list.extend(configs(...))` 再 `list.push(agent-check)`，让 `app` / `compile` 排在前面，`agent-check` 落到末位。

**验证**：`cargo test` → `test result: ok. 18 passed; 0 failed`。

**仍未验证**：宿主 Run 面板是否确实按列表顺序决定默认选中项——由用户重装 0.5.4 后在 IDE 内确认。
# 验证记录

日期：2026-11-16。

## 0.5.3 CreateProcess error=206 修正与 java -jar 实测（2026-11-16）

用户项目 D:\workspace\AITravel\Back（yudao-server，Spring Boot 2.7.18）用 spring-boot:run 启动时报告：

```
[INFO] Attaching agents: []
Could not exec java: Cannot run program "C:\Program Files\Java\jdk1.8\jre\bin\java.exe"
(in directory "D:\workspace\AITravel\Back\yudao-server"): CreateProcess error=206, 文件名或扩展名太长。
```

**根因（实测，不是推测）**

- mvn -q -f yudao-server/pom.xml dependency:build-classpath 实测 classpath = **41,439 字符，385 个依赖条目**。
- spring-boot:run 会 fork 一个新的 java 进程，把整条 classpath 展开进命令行；Windows CreateProcess 的命令行上限是 **32,767**，41,439 超出 8,672 字符，必然是 error=206。
- mvn 在 Windows 上是 .cmd，还要先经 cmd.exe 转发（上限 8,191），插件里的 SHELL_ARGV_LIMIT = 7000 就对应这条约束。
- **JDK 8 没有 @argfile**（JDK 9+ 才支持把参数写进文件），所以无法把 classpath 挪出命令行。
- 改 Maven 本地仓库路径也救不了：.m2\repository（29 字符）换到 D:\r（4 字符）可省 25×385 ≈ 9,625 → 31,814 勉强过线，换到 D:\m2\repository 只省 13×385 = 5,005 → 36,434 仍超。太脆，不作为方案。
- 附带发现：用户 JAVA_HOME 指向的 C:\Program Files\Java\jdk1.8 是 **32 位** JVM（sun.arch.data.model = 32、os.arch = x86、OpenJDK Client VM），既加载不了 jrebel64.dll，堆上限也只有 1.5G 左右。本机另有 64 位 C:\Users\admin\.jdks\corretto-1.8.0_482。

**修法（已实测通过）**

改用 java -jar 直接启动已有的 fat jar，classpath 在 jar 内部的 BOOT-INF/lib/，命令行只剩一百多字符：

```
"C:\Users\admin\.jdks\corretto-1.8.0_482\bin\java.exe" ^
  -agentpath:C:/Users/admin/AppData/Roaming/JetBrains/IntelliJIdea2024.3/plugins/jr-ide-intellij/jrebel6/lib/jrebel64.dll ^
  -Dfile.encoding=UTF-8 -jar yudao-server\target\yudao-server.jar
```

- 该命令行 **188 字符**（相对 41,439 缩小约 220 倍）；经 cmd.exe 包装后 282 字符，仍远低于 8,191。
- yudao-server.jar 实测 206,558,347 B，BOOT-INF/ 383 条目、BOOT-INF/lib/*.jar 364 个、Main-Class: org.springframework.boot.loader.JarLauncher、Start-Class: cn.iocoder.yudao.server.YudaoServerApplication → 确认是 fat jar。
- **实测启动成功**（WMI Win32_Process.Create 返回 0，PID 25028）：日志出现 Starting YudaoServerApplication using Java 1.8.0_482、The following 1 profile is active: "local1"、Tomcat initialized with port(s): 48080、Druid 数据源初始化、Redisson 连接 127.0.0.1:6379、Flowable 引擎初始化，**全程没有 error=206**。
- JRebel Agent 同时确认可用：JRebel: License acquired from License Server: https://jrebel.juqiantong.com、JRebel: Licensed to admin.，并对 D:\workspace\AITravel\Back\yudao-module-scm\yudao-module-scm-biz\target\classes、...\yudao-module-scm-api\target\classes 及其 src/main/resources 打印 will be monitored for changes → 热部署链路成立。
- 该次实测未等到 Started YudaoServerApplication（日志停在 Flowable eforeInit()），测完已停止进程并释放 48080 端口。因此"服务完整启动到 Started"仍属未验证。

**代码改动**

- src/lib.rs 新增 ind_fat_jar()：在 {module}/target/*.jar 中挑选可运行的 fat jar，排除 -sources.jar、-javadoc.jar、-plain.jar、.original。setup() 找到时自动把 launch 设为 "java"、java_args 设为 ["-jar", <相对路径>]，否则维持 maven-boot。
- src/lib.rs 新增 java_program()：launch = "java" 时从设置项 javaPath 读 JDK 绝对路径，留空回落 "java"（走 PATH）。configs() 的返回类型由 (&str, Vec<String>) 改为 (String, Vec<String>)。
- settings.schema.json 新增 javaPath。
- 新增测试断言：未设 javaPath 时 configs()[0].program == "java"。cargo test **18 passed / 0 failed**。
- 构建 cargo build --release --target wasm32-wasip2 成功，dist/plugin.wasm **387,912 B**；安装包 elease/echo-jrebel-0.5.3.oiplugin **165,818 B**，sha256 3367FA4571873EA44BDECFA742EFBFA82F3BE83C4F3074A02386CA98576C31A7，11 条目，plugin.toml 在根、无多余顶层目录。

**仍未验证**：0.5.3 在 IDE 内的安装与加载、java -jar 模式下热更新一次真实类变更是否被判为 reloaded、javaPath 设置项在设置面板的实际渲染。
日期：2026-11-14。

0.2.0：16 项测试通过（包含一次真实5秒等待的原生宿主模拟测试），覆盖5秒边界与连续修改重新计时、保存回声去重、编译中多个改动合并、过期完成事件忽略、暂停清除排队但不中断当前编译、保存失败不启动编译、失败结果提示、项目隔离和编译状态持久化、所选模块路径过滤、首次开启不保存已有工作，以及原有7项测试。新增自动编译未在用户 IDE 内安装联调；之前 PID 19260 的 JRebel V1→V2 验证属于旧版手动编译链路，不能当作新版自动编译已验证。

0.1.1 修正：用户实际安装 0.1.0 时，宿主拒绝 Tools 菜单中的 `submenu` 字段。已删除全部六处；命令直接显示在 Tools 菜单中。新增 TOML 配置回归测试，7 项测试通过，重新构建和 WASM 验证通过，并检查最终 0.1.1 安装包确实不含 `submenu`。仍未在 IDE 内重新安装验证。

- `cargo test --locked`：6 项通过，0 项失败。测试包含路径越界和 XML 转义、Agent 参数/Maven fork 参数、已有映射备份和幂等生成、项目存储隔离与禁用、无效配置不写文件、写入权限拒绝时保留旧文件且不启用项目。
- `cargo build --locked --release --target wasm32-wasip2`：成功。编译器 Rust 1.100.0（2026-11-09 发布，已核实该版本号真实存在），官方 SDK 来自 OpenIDEA v0.1.44，WIT API 1.7.0。
- `wasm-tools validate dist/plugin.wasm`：成功，wasm-tools 1.263.0。
- `wasm-tools component wit`：确认导出 `openidea:plugin/run-configurations@1.7.0`、`lifecycle`、`commands`、`event-handler`；OpenIDEA 接口导入均为 1.7.0。
- 安装包 ZIP 内容检查：根目录含 `plugin.toml`、`settings.schema.json`、`README.md`，以及 `dist/plugin.wasm`。

以上是源码测试、构建、WASM 格式与打包检查，不等同于 IDE 运行验证。没有运行官方 `openidea-plugin check`，没有修改现有 OpenIDEA 安装/授权/项目配置，也没有安装插件或使用 JRebel 加载真实应用。界面、宿主加载、运行配置刷新、Windows Maven 启动、真实授权和热更新都需进一步联调。不能据此承诺与 IDEA 等同或覆盖所有框架、JDK 和构建布局。

工具链和中间文件保存在本次工作目录的 `work/`，没有把 Rust 加入用户全局 PATH。源码附带官方 SDK，构建时无需依赖该工作目录。

## 0.5.2 状态项与启动链路修正（2026-11-16）

- Echo JRebel 的插件 API 运行组件基于随源码附带的 API 1.7 SDK。状态项**不使用** `placement` 字段（宿主 manifest 无此字段），而是 `contributes.statusBar` 静态声明 + `host::set_window_status_item` 动态覆盖，属 API 1.4 起的标准能力，无需 API 1.9。原文关于 `placement = "mainToolbar"` 与 API 1.9 的描述与代码不符，已作废。
- **`ui` 不是合法能力名，0.5.1 因此装不上。** 直接读 `D:\dev\OpenIDEA\openidea.exe`（0.1.45）里 `ide_extension::capability` 模块的字符串表，合法能力名完整列表为：`project.read`、`editor.read`、`editor.write`、`project.write`、`ide.commands`、`database.sources`、`vcs.read`、`vcs.write`、`storage`、`secrets`、`events`、`events.input`、`clipboard`（其余是 `fs.read:<path>`、`net:<host>`、`process:<prog>`、`lsp:<server>` 这类带值形式）。表里**没有 `ui`**，写进 `required` 会命中 `unknown capability` 分支使 manifest 校验失败。
- 实测现象与上述结论一致：0.5.1 的包被解到 `plugins\.downloads\echo-jrebel-0.5.1-25708`，但 `plugins\local.jrebel-integration\` 下**没有生成 `0.5.1` 版本目录**，`active` 指针停在 `0.5.0`，日志无任何 install/deny 记录（静默失败）。0.5.2 已移除 `ui` 声明。
- 状态项动态更新不依赖额外能力声明；`set_window_status_item` 的失败仍写 Warn 日志（`src/auto.rs:181`），便于排查。
- 目标宿主实测版本：**OpenIDEA 0.1.45**（`D:\dev\OpenIDEA\openidea.exe` FileVersion），落在 `engines.openidea = "^1.7"` 区间内。

### 本轮实际执行（2026-11-16，Rust 工具链为本次新装）

- 工具链：`rustup` 装入 `stable-x86_64-pc-windows-gnu`（镜像缺 MSVC Build Tools，改用自带 mingw 链接器的 gnu 目标），`rustc 1.100.0 (0ef1bc386 2026-11-09)`。已核实该版本号真实存在。
- `cargo test`：**18 项通过，0 项失败**（含改后的 `native_agent_and_forked_maven_jvm_have_correct_quoting`、`mappings_keep_backups_and_are_idempotent`）。
- `cargo build --release --target wasm32-wasip2`：成功，产物 380,464 字节。
- `build.ps1` 端到端执行成功：Java Agent 用 `javac --release 8` 编译并打 jar，`cargo test --locked` + wasm 构建通过，产出 `release/echo-jrebel-0.5.1.oiplugin`（162,067 字节）。
- 包结构检查（11 条目，`plugin.toml` 在根，无多余顶层目录）：`dist/plugin.wasm` 380,464、`dist/echo-agent.jar` 8,484、`dist/OPENIDEA-SDK-LICENSE` 11,560、`plugin.toml` 3,025、`settings.schema.json` 969、`README.md` 5,371、`VERIFICATION.md` 3,697、`THIRD_PARTY_NOTICES.md` 682、`docs/` 三项。
- 组件格式检查（读取前 12 字节）：`00 61 73 6d 0d 00 01 00` —— 合法 wasm magic，version 字段 layer = 1，确认产物是 **WebAssembly Component** 而非 core module。
- `wasm-tools validate` / `wasm-tools component wit`：**未执行**。`cargo install wasm-tools` 在 gnu 目标下两次失败（`dlltool.exe` 无法 CreateProcess），已停止该路线，改用头部字节检查替代，接口版本以随源码附带的 `openidea:plugin@1.7.0` WIT 为准。

### 仍未验证

- 未在 IDE 内安装、加载、启动或联调；状态项是否真的刷新、运行配置刷新、Windows 下 Maven 真实启动均待实测。
- 用户线上已装到 0.5.0（`grants.json` 记录 `version: 0.5.0`、`packageHash: e043f374…`）；0.5.1 装不上（原因见上），0.5.2 待安装验证。

## 0.6.0 debug 引擎：宿主 java-classes-redefined 事件接入（2026-12-17）

- 宿主契约来自 OpenIDEA 0.1.60 随包 WIT（`openidea:plugin@1.23.0`，API 1.23）：事件 `java-classes-redefined`，负载 `{session, config, classes, error}`；`config` 在 attach 时为 null，`error` 在成功时为 null。插件随包 SDK 已更新到 1.23（`vendor/openidea-plugin/wit`），`plugin.toml` 的 `engines.openidea` 提升为 `^1.23`，`activation` 追加 `on-event:java-classes-redefined`，版本 0.6.0。
- 实现：新增 `src/redefined.rs`，激活时订阅 `EventKind::JavaClassesRedefined`；只处理 `enabled && engine == "debug"` 的项目。成功事件（`error` 为空且 `classes` 非空）把 `{seq, session, config, classes, error:null}` 写入项目内 `.echo-agent/refresh-request.json` 并记录状态/通知；失败事件只记录并报错，不发刷新请求；空 `classes` 忽略；非 debug 引擎忽略；同项目多窗口 3 秒内完全相同的成功事件只处理一次。
- Agent：`echo-agent.jar` 新增 `mode=refresh-only`（`agent/build.ps1` 编译通过，产物 12,247 字节）：不扫描 class、不调用 `redefineClasses`，每 200ms 轮询同目录 `refresh-request.json`，内容变化才刷新一次；`SpringRefresher` 通过 `Instrumentation.getAllLoadedClasses()` 找到 `LiveBeansView`，反射读取其 `private static final applicationContexts` 字段（已用 `javap -p` 核对本机 `spring-context-5.3.39.jar`：真实类没有公开的 `getApplicationContexts()`，只有该私有字段与包内注册方法），再按 `ContextRefresher.refresh()` → `RefreshScope.refreshAll()` → `ConfigurationPropertiesRebinder.rebind()` 的优先级调用 Spring Cloud 刷新 Bean。
- Rust：`cargo test` **31 项通过，0 项失败**（新增 `redefined::tests` 5 项：负载契约、成功写请求、失败/空/非 debug 不刷新、重复投递去重与新事件再次请求、状态展示）。
- 真 JVM 桩验证（JDK 17.0.12，`target/refresh-it`，非真实 Spring 工程）：用桩类模拟 `LiveBeansView`（私有 static final Set，无公开 getter）与 `ContextRefresher.refresh()` 计数，`-javaagent:echo-agent.jar=...agent.properties`（`mode=refresh-only`）启动。结果：`status.json` 先为 `state=ready, mode=refresh-only`；写入第一条请求后变为 `state=refreshed, class=spring, message="Spring refresh: 1 refreshed, 0 failed, 0 context(s) without refresh beans"`；原样重写同一文件 1.2 秒后刷新计数仍为 **1**；写入不同 `seq` 的请求后计数变为 **2**。已用 `javap` 核对 `ContextRefresher.refresh(): Set<String>`、`RefreshScope.refreshAll(): void`、`ConfigurationPropertiesRebinder.rebind(): void` 签名与反射调用一致。
- 未验证：未安装到真实 OpenIDEA 0.1.60 跑完整调试会话，未在真实 Spring Boot / Spring Cloud 服务上验证刷新效果与断点保持；未验证 Maven 模式与多服务同项目并存场景（Agent 仍受每项目一个实例锁约束，刷新请求按项目目录投递，请求内携带宿主会话 id 仅用于记录与去重）。真实 Spring Cloud 刷新依赖目标 JVM 中可用的 `spring-cloud-context` 刷新 Bean；无该依赖的普通 Spring Boot 仅方法体已被宿主重定义，状态会显示 `refresh_skipped`。

## 0.6.1 debug 引擎启动修复：error=206（2026-12-17）

- 现象：用户选中 `Debug: Run Application（宿主重定义 + Spring 刷新）` 启动 AITravel Back 时，插件生成的仍是 `mvn -f yudao-server/pom.xml spring-boot:run ...`；Maven `spring-boot:run` fork 的 `java.exe` 展开 364 个依赖的 classpath 超 Windows CreateProcess 32,767 字符上限，报 `CreateProcess error=206, 文件名或扩展名太长`，`Attaching agents: []`，Spring Boot 未启动。
- 修复（`src/lib.rs`）：`configs()` 对 `engine == "debug" && launch == "maven-boot"` 先用 `debug_fat_jar(root, module_app)` 定位模块 `target/` 下的 Spring Boot fat jar（经 `host::project_of(root)` / `host::projects()` 找项目，`find_fat_jar` 排除 `-plain/-sources/-javadoc/.original`）；找到后生成 `java [agent flags][jvm args] -jar <module>/target/<name>.jar [app args]`，让 OpenIDEA 调试器的 JDWP 参数直接作用在该 java 进程上。找不到 fat jar 时暂回退原 Maven 分支；debug 引擎额外提供一个 `package` 运行配置（`Debug: 打包 Fat Jar（首次/改依赖后运行一次）`，program=`build_tool`，compile_args 末项 `compile`→`package`，保留 `-T 1C -pl <app> -am -DskipTests`）。
- 实测打包：`mvn -B -T 1C -DskipTests -pl yudao-server -am package` 成功（1:04），产物 `D:\workspace\AITravel\Back\yudao-server\target\yudao-server.jar` **208,220,138 字节**（Spring Boot 可执行 fat jar，非 `-plain`）。
- 测试：新增 `tests::debug_engine_launches_fat_jar_directly_and_offers_package`（MockHost 工程 `/project` 放入 `yudao-server/target/yudao-server.jar`：断言 debug 配置 program=`java`、`-jar` 后紧跟该 jar、无 `spring-boot:run`、带 `spring.profiles.active=local1`、有 package 配置且末项为 `package`）；`cargo test --offline` **32 项通过，0 失败**；版本号 0.6.0→0.6.1（Cargo.toml/Cargo.lock/plugin.toml/README）。
- 真 JVM 冒烟（本机，不经过 IDE 调试器）：`java -javaagent:C:/Echo/echo-agent.jar=file:///D:/workspace/AITravel/Back/.echo-agent/agent.properties -Dspring.profiles.active=local1 -jar yudao-server/target/yudao-server.jar --server.port=0`。日志实测 `[Echo Agent] ready Refresh-only mode: waiting for host java-classes-redefined refresh requests`，`.echo-agent/status.json` 为 `mode=refresh-only,state=ready`；Spring Boot 日志 `Tomcat started on port(s): 6405 (http)`、`Started YudaoServerApplication in 42.488 seconds`，随后已终止该冒烟进程并清理状态文件。未验证项：OpenIDEA 调试器对 `java -jar` 配置实际注入 JDWP 后点击绿色虫子的完整会话（需用户重启 IDE 加载 0.6.1 后确认）。
- 发布件：`release/echo-jrebel-0.6.1.oiplugin`，installed to `%APPDATA%\ai.l0ng.openidea\plugins\local.jrebel-integration\0.6.1\`，active 指针 0.6.0→0.6.1；wasm sha256 `9051b8b4e025311d0862a78d1c39fdf359fa826202836d2c23fc69b0077fc3d0`（安装目录与仓库 dist 一致）。
- 0.6.2 根因与修复（2026-12-17 17:44）：用户重启 OpenIDEA 后日志仍是 mvn spring-boot:run 且 error=206。核对进程创建时间 17:41:34、active=0.6.1、grants version=0.6.1、缓存 contributions 前缀 9c62... 已刷新，确认宿主确实加载 0.6.1；问题在 ind_fat_jar 使用 Project::find_files，而 SDK 文档明确 ignored files are skipped，真实项目 yudao-server/target/ 被 .gitignore 忽略故返回空，mock 不模拟 ignore 导致单测假绿。修复：读取模块 pom.xml，按 inalName / <artifactId>.jar / <artifactId>-<version>.jar / 目录名推导候选，改用 Project::exists（明确包含 hidden and ignored）探测；新增单测 at_jar_is_found_via_exists_even_when_target_is_ignored。cargo test --offline 33 passed；uild.ps1 exit 0。
- 0.6.2 发布与安装：elease/echo-jrebel-0.6.2.oiplugin 214,358 字节，package sha256 e618c2c4bb947380e551c032c9b05bf93a3852bfcdb5221e151f5af4259813ab；安装到 %APPDATA%\ai.l0ng.openidea\plugins\local.jrebel-integration\0.6.2\，.package-hash 已写，previous=0.6.1，ctive=0.6.2；安装目录 dist/plugin.wasm sha256 714ae7a4ec108793d0cba575a7a0d7492797f65e69f2cddd28bc8cee0ce7b8df。fat jar sha256 $jar。待用户再次完全重启 OpenIDEA 后验证真实调试命令。
- 0.6.3 控制台布局（2026-12-17 17:51）：`Integration::render` 中把 `.actions`（运行服务/编译更新/配置模块/自动编译/切换引擎/查看重载记录）与 `.foot`（提示 + 重置配置）从 `<section>` 模块长列表之后移到之前，DOM 顺序变为 header → status → notice → actions → footer → section(modules)。新增 `tests::console_controls_render_above_the_module_list`，对真实 render 输出断言 actions、reset 及 7 个 data-action 位置均早于 `<section class="section">` 和 `<ul>`。`cargo test --offline` 34 passed；`build.ps1` exit 0。
- 0.6.3 发布与安装：`release/echo-jrebel-0.6.3.oiplugin`，package sha256 `3777c32164304bd9080388585a98b885dcd14d9569858950b784898a79c8b7d9`；安装到 `%APPDATA%\ai.l0ng.openidea\plugins\local.jrebel-integration\0.6.3\`，`previous=0.6.2`，`active=0.6.3`；dist/plugin.wasm sha256 `a9b3be56b3b4b46bec3b9bb020b3fa6a30f7e2fbea817f007dfd6faa84596f1b`（477,380 B）。待用户重开 OpenIDEA 后目视确认控制台顶部操作区；未做真实 IDE 内截图验证。
- 0.6.4 debug 自动化闭环（2026-12-17 18:34）：`auto.rs` 自动编译成功后标记 `.class` 已更新但 fat jar 过期，经 300ms 定时器调用宿主 `debug.reloadChangedClasses`；宿主重定义后照旧由 `java-classes-redefined` 事件写入 refresh 请求。fat jar 缺失/过期时：插件面板「运行服务」先 `host::start_run("package")` 并 `start_after_package=true`，打包成功后自动启动 app；编译成功且服务未运行时后台重打；服务运行中只标记 stale，停服后补打，避免覆盖在用的 jar。新增 `RunStarted` 跟踪 app/package 运行状态；后台打包进行中再点「运行服务」会补记 `start_after_package=true`，打包成功后照常自动启动；新增 7 项单测（共 41 项）。
- 0.6.4 构建证据（2026-12-17 18:34）：`powershell -NoProfile -ExecutionPolicy Bypass -File .\build.ps1`（PATH 补 `C:\Users\admin\.cargo\bin`）退出码 0；`cargo test --locked` **41 passed; 0 failed**（含修复等待分支后的复测）；release wasm 491,472 B sha256 `aa2bed0e371e4f5db0cbe99548f9e09d400fece0d7befa7be4f4e30082638a0f`；release/echo-jrebel-0.6.4.oiplugin 221,164 B sha256 `c578bc93f6e7e3fe06893c475371134da7496d0b56a335b4ed5675f73345095c`（含更新后的 README/验证记录重新打包）。为不打断主人正在用的 OpenIDEA，**未安装、未重启、未改 active**（仍为 0.6.3）。未验证：真实 IDE 调试会话里自动触发重定义、以及真实 Maven 重打 jar 的端到端流程；仅在 MockHost 单测验证。
- 0.6.5 界面体验/状态/清理（2026-12-17）：`lib.rs` 控制台新增模块搜索、默认 8 项折叠/展开、全选与批量启用/停用（`module-batch`，仍由 `batch_toggle` 保证至少保留一项启用并重新校验/生成/保存映射）、操作区 `position:sticky` 吸顶；顶部 `reload_panel` 常驻最近一次重载结果，失败加 `reload fail` 标红并显示错误；`redefined.rs` 的 State 新增 `history`（默认空兼容旧存储），保留最近 8 条成功/失败记录且 `recent()` 按新→旧返回，状态文本同步附最近记录；引擎选择只保留 Debug 迁移入口，控制台仅在旧引擎时显示“迁移到 Debug 引擎”。`build.ps1` 打包后删除 release 旧 `.oiplugin`；旧安装目录 `0.5.9/0.6.0/0.6.1` 已删除，保留 active=0.6.3 与 previous=0.6.2。`cargo test` **44 passed; 0 failed**（新增 2 项：失败状态/搜索批量历史渲染、批量启用停用与禁止全停）。未做真实 IDE 视觉点验（不打断正在运行的 OpenIDEA）。

## 0.6.6 Spring profile 占位符修复与运行配置重载提示（2026-12-18）

- 现场证据：用户在 oaV2 项目选了 `Debug: Run Application（宿主重定义 + Spring 刷新）`，但 OpenIDEA 仍执行缓存的 `mvn spring-boot:run` 并在大 classpath 处报 `CreateProcess error=206`。保存的插件配置为 `engine=debug, launch=java, pom=ruoyi-admin/pom.xml, profile=@profiles.active@`；该值来自 `application.yml` 的 Maven 资源占位符，旧版 `first_profile` 只检查空白，把它当成真实 profile 注入。根 `oaV2-server/pom.xml` 的 `dev` profile 声明 `<activeByDefault>true</activeByDefault>`，属性 `profiles.active=dev`；模块 `ruoyi-admin/pom.xml` 的父 POM 是 `oaV2-server`。
- 修复（`src/lib.rs`）：`first_profile` 拒绝含 `@` 或未解析 `${...}` 的值，`${VAR}` 无默认值时不再把变量名当 profile；`default_profile_in_pom` 先剥离 XML 注释，只接受 `activeByDefault=true` 的 profile，优先读其 `profiles.active`，缺省回退 profile id；`default_maven_profile` 从配置的模块 POM 向上查找父 POM 的默认 profile，并先要求启动模块 POM 真实存在。`load` 在检测到旧占位符时修复并写回 storage；`configure` 对手动编辑结果再次修复；`configs` 无论配置是否经 `load` 都只注入解析后的确定性 profile，找不到默认值就留空，绝不输出 `@profiles.active@` 或 `${...}`。
- 提示：保存配置、首次自动保存、迁移旧引擎及重复执行迁移时，均明确需完全重载 Echo JRebel 插件（或重启 OpenIDEA）以刷新宿主缓存的运行配置；只改模块映射才可仅重启服务。不调用私有/不支持的宿主接口刷新运行配置，也不自动重启 IDE。
- 自动化：`cargo test --locked` **48 passed; 0 failed**。新增 `maven_default_profile_is_resolved_from_parent_pom`（含 XML 注释、非默认 profile、父 POM 向上查找、缺失模块不误猜）、`stale_profile_placeholder_is_repaired_and_never_reaches_launch_arguments`（旧存储自动修复落盘、绕过 load 仍不输出占位符、无默认值留空）、`edited_config_repairs_profile_and_tells_user_to_reload_host_config`、`migration_repairs_old_profile_and_explains_host_reload_requirement`；另扩充 `spring_profile_is_read_from_application_yaml` 对 `@...@` / `${VAR}` 的断言。
- 构建：`powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\build.ps1` 退出码 0；`release/echo-jrebel-0.6.6.oiplugin` **235,873 字节**，SHA-256 `0003616c754dc94212757ddae5848286cd09ca15cb2beb49aa5da1c6fd549a23`；`dist/plugin.wasm` **530,433 字节**，SHA-256 `a9d35e4c684d08cc5369da96e41acf17b229d4e1c1c319ae0889e35fe84360b6`；`dist/echo-agent.jar` 未改（12,247 字节）。解包核对 11 个条目，`plugin.toml` 版本 0.6.6、API `^1.23`、保留 `on-event:java-classes-redefined`。安装目录 active 仍为 **0.6.5**、previous 0.6.3，本轮未写入安装目录、未重载或重启 OpenIDEA。
- 未验证：未在真实 oaV2 + OpenIDEA 调试会话中加载 0.6.6 后启动；真实首次 `load` 触发 storage 写回、IDE 重载后宿主是否重新展开最新 Debug 配置及 oaV2 启动结果需加载 0.6.6 后确认。解析规则只覆盖 POM 的 `activeByDefault` 与 `profiles.active`/profile id；不解析 `settings.xml`、`-P` 或系统环境变量激活的 profile。

## 0.7.0 Spring Profile 跟随 Maven 面板（2026-12-18）

- 用户体验：oaV2 在 Maven 面板取消勾选 `dev`、只启用 `local` 时，旧版仍因 POM 的 `activeByDefault=true` 注入 `dev`，或把自动值写死在项目配置里。0.7.0 新项目默认 `profile_mode=auto`，不再把自动值写入项目配置；每次生成启动参数时读取 `.idea/workspace.xml` 中 `explicitlyEnabledProfiles`，并在面板切换后下一次启动立即生效，不需要重载插件。
- 解析优先级：`jvm_args` 中最后一个 `-Dspring.profiles.active=` 最高；其次 `manual` 模式的手动值（允许显式留空表示不注入）；`auto` 模式先用 Maven 面板已启用列表的第一项，没有显式启用项时才回退到启动模块父链 POM 的 `activeByDefault` 默认 profile（若它在 Maven 面板被显式停用则不启用）。控制台顶部显示当前值和来源，`profile-select` 可切换跟随、已发现候选或自定义值。解析放在 `configs` 生成阶段，因此无需调用宿主私有刷新接口。
- 兼容：`profile_mode` 缺失的旧配置自动迁移；真实显式手动值保留（等于默认值时改为跟随以免固定），占位符、空值、多值取首个旧值转自动。旧 `load` 会修正并写回存储，`configure` 的手动编辑仍可覆盖。`profile_mode=manual` 的非法值由 `validate` 拒绝，自动来源始终经过合法性规范化。
- 单测：`cargo test --offline` **54 passed; 0 failed**。新增 10 项覆盖 workspace.xml 显式列表、停用默认值、优先级和来源、POM 回退、旧配置迁移、选择器手动覆盖/恢复自动、控制台展示，以及原有启动参数、引擎、自动编译与增量编译测试回归。
- 构建（2026-12-18）：`powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\build.ps1` 退出码 0；`cargo test --locked` **54 passed; 0 failed**。`release/echo-jrebel-0.7.0.oiplugin` **243,861 字节**，SHA-256 `b32fe34db64982956ef941960bee254e2f6976f9298d08d62ad1eaa4971ad094`，解包 11 个条目；`dist/plugin.wasm` **547,467 字节**，SHA-256 `ff2e5c4d9b8f9e5b580378cb9906939666aa662ecf5693eb8d3f296f39afdef1`；`dist/echo-agent.jar` 12,247 字节，SHA-256 `e057eeb267558cdd45be8d5aa1b2226673eabc5dfa63207112a85c0db7b08543`。安装目录 active 仍为 **0.6.6**、previous 0.6.5；本轮没有写入安装目录、重载或重启 OpenIDEA。
- 未验证：未在真实 oaV2 + OpenIDEA 会话中安装 0.7.0 验证面板切换后的实际启动命令和 Spring 启动结果；自动化使用 MockHost 工程文件，覆盖 `.idea/workspace.xml` 格式、优先级、存储迁移与 UI 渲染。Maven 面板实际写入文件可能按 IDEA 版本有所不同，优先读取的是已确认的 `explicitlyEnabledProfiles` / `explicitlyDisabledProfiles` 选项。

## 0.8.0 预览版：内嵌 Agent、首次使用与独立打包（2026-12-18）

- 改动前备份：`target/backup-before-0.8.0-20261218-101745`（含改动前 `src`、`build.ps1`、`Cargo.toml/lock`、`plugin.toml`、`settings.schema.json`、`README.md`、`VERIFICATION.md`、`docs`、`dist`、`release`、`agent`；未提交、未推送、未安装、未重启 OpenIDEA）。
- 内嵌 Agent：`src/echo.rs` 用 `include_bytes!("../agent/dist/echo-agent.jar")` 把构建时的 Echo Agent 0.8.0 字节内嵌进 wasm；首次需要时通过 SDK 可信接口 `host::fs::write_bytes` 释放到插件私有数据目录 `echo-agent-0.8.0.jar`，已存在时校验字节一致（损坏则重写）。不再扫描/自动加载项目 `.echo-agent/echo-agent.jar`，也不回落到旧的无版本 `echo-agent.jar`；手填 `echoAgentJar` 始终优先。释放失败时错误提示明确要求填写新版 `echo-agent-0.8.0.jar` 绝对路径。
- 首次使用与文档：`src/lib.rs` 空态曾增加 4 步快速开始（最终验收已删除，仅保留主按钮）；`README.md` 重写快速开始、兼容条件（API `^1.23`）、引擎限制、手动 Spring 刷新、权限、升级回退与故障说明；旧版更新记录迁移到 `CHANGELOG.md`；`docs/plan.md` 已删除并改为更新后的 `docs/design.md`，包内不再含相互冲突的旧计划。版本同步为 0.8.0（`Cargo.toml`/`Cargo.lock`/`plugin.toml`），品牌 Echo Hot Reload，插件 ID 保留 `local.jrebel-integration`。
- 打包脚本：`build.ps1` 不再删除历史 `.oiplugin`、不再覆盖 `release/echo-agent.jar`；新增 `release/echo-hot-reload-0.8.0.oiplugin` 与 `release/echo-agent-0.8.0.jar`，包内新增 `CHANGELOG.md`，不再包含 `docs/plan.md`。
- Rust 测试：`cargo test --locked --offline` → **63 passed; 0 failed**（含新增/更新：版本化内嵌 Agent 释放与不误选旧/项目 JAR、手填优先、损坏文件重写、首次使用与引擎选择回归）。
- Java 桩测试：`javac --release 8` 编译 `EchoAgent.java` + `EchoAgentReliabilityTest.java` 到 `target/echo-hot-reload-java-it-classes`，运行 `java -Decho.test.dir=target/echo-hot-reload-java-it -cp ... dev.echo.agent.EchoAgentReliabilityTest` → `EchoAgentReliabilityTest: 2 scenarios passed`（残留请求忽略、错误目标拒绝、重复/旧序号不覆盖、锁冲突不覆盖状态）。
- 完整构建：`.\build.ps1`（PATH 补 `C:\Users\admin\.cargo\bin` 与 `D:\dev\Jdk17\bin`）退出码 0；产出 `release/echo-hot-reload-0.8.0.oiplugin`、`release/echo-agent-0.8.0.jar`、`dist/plugin.wasm`、`dist/echo-agent.jar`。
- 新包校验（解包到 `target/verify-0.8.0`，11 个条目，无 `docs/plan.md`）：manifest `id=local.jrebel-integration`、`name=Echo Hot Reload`、`version=0.8.0`、`engines.openidea=^1.23`、`wasm=dist/plugin.wasm`、保留 `on-event:java-classes-redefined`；声明 12 个命令：`auto-toggle`、`reload-status`、`refresh-spring`、`engine-select`、`setup`、`configure`、`run`、`compile`、`check`、`disable`、`reset`、`open-settings`。资源哈希：`dist/plugin.wasm` 607,452 B、`dist/echo-agent.jar` 15,762 B，解包后 SHA-256 分别与仓库 `dist/plugin.wasm`、`dist/echo-agent.jar` 和 `release/echo-agent-0.8.0.jar` 完全一致（jar 含构建时间戳，每次重建哈希会变化，以构建后校验脚本输出为准）；`dist/OPENIDEA-SDK-LICENSE` 11,560 B SHA-256 `3ddf9be5c28fe27dad143a5dc76eea25222ad1dd68934a047064e56ed2fa40c5`。
- 旧产物保留校验：`release/echo-jrebel-0.7.0.oiplugin` 243,861 B SHA-256 `b32fe34db64982956ef941960bee254e2f6976f9298d08d62ad1eaa4971ad094` 未变；`release/echo-agent.jar` 12,247 B SHA-256 `e057eeb267558cdd45be8d5aa1b2226673eabc5dfa63207112a85c0db7b08543` 未变。
- 未验证：未在真实 OpenIDEA `^1.23` 会话中安装 0.8.0 包、未验证宿主实际写入插件数据目录后的 Agent 加载与真实调试热重载联调；本轮未安装、未提交、未推送、未操作数据库。

## 0.8.0 最终独立验收与修复（2026-12-18）

### 审查发现与修复
- 可信会话绑定方案（已被后续最终修正撤销）：本轮曾让 Agent 把有效请求的 `session` 写入 `status.json.host_session`，插件在事件 session 与它相同时自动写刷新请求；但 SDK 并无可靠宿主 session 到 JVM 映射，手动刷新不能推导出后续自动授权，最终方案已全部移除自动写请求与请求持久化绑定，见下方「0.8.0 最终修正：禁止从手动刷新推导自动授权」。
- 状态真实性：面板此前只要 `status.json` 不是 `stopped` 就显示“Agent 运行中”，进程被强杀或最近操作失败时也会误报。修复：`AgentPresence` 区分失败状态（`reload_failed`/`restart_required`/`refresh_failed`/`error`），面板文案改为“Agent 最近状态正常 / Agent 最近操作失败”，不再把状态文件当作进程存活证明。
- 空态教程：删除 `src/lib.rs` 空态中的四步“快速开始”列表，只保留说明与主按钮“初始化项目”；新增回归测试断言空态不再包含 `quickstart`/`快速开始`。
- SDK 权限与内嵌路径复核：`host::fs::plugin_dir` / `read_bytes` / `write_bytes` 位于 SDK 文档明确无需 `fs.*` 授权的插件私有目录；`plugin.toml` 只声明实际使用的 `project.read/write`、`storage`、`events`、`editor.read`、`ide.commands` 及可选 `build.read`/进程能力，未新增网络或越界文件权限。内嵌 Agent 仅释放为插件私有目录的 `echo-agent-0.8.0.jar`，不扫描项目 JAR，不回落到无版本旧 JAR，手填 `echoAgentJar` 始终优先。

### 自动化与真 JVM 实测
- `cargo test --locked`：**65 passed; 0 failed**（新增 `empty_state_shows_primary_setup_action_without_four_step_tutorial`、`agent_presence_marks_failed_agent_states_separately_from_ready`）。
- Java 桩测试：`javac --release 8` 编译 `EchoAgent.java` + `EchoAgentReliabilityTest.java` 到 `target/acceptance-java-test/classes`，运行结果 `EchoAgentReliabilityTest: 2 scenarios passed`；覆盖残留请求不刷新、错误目标拒绝、重复/旧序号不覆盖回执、锁冲突不覆盖状态（有效请求不再写入 `host_session`，见最终修正）。
- 真 JVM 方法体重载（`target/acceptance-jvm-reload`，从最终 0.8.0 包解包到 `target/verify-0.8.0-final/dist/echo-agent.jar` 后实际 `java -javaagent:<包内 jar>=...`）：同一进程 PID `50952` 输出由 `VALUE=1` 变为 `VALUE=2`，Agent 记录 `state=reloaded, class=Demo, reload_count=1`，会话 UUID 不变，未重启 JVM。
- 真 JVM 双进程锁冲突（同一包内 jar）：第一进程运行中启动第二 JVM 使用同一配置，第二进程 stderr 输出 `START_FAILED: ... LOCK_CONFLICT`，主类仍正常输出 `SECOND_JVM_OK`，`status.json` 字节级未变。
- 真 Spring 刷新与旧请求处理（`target/acceptance-spring-refresh`，同一包内 jar，本地 `spring-context 5.3.39` + `spring-cloud-context 3.1.8`，`mode=refresh-only`）：启动前残留请求被忽略；错误目标请求 `state=refresh_failed`；有效请求 `seq=10` 调用真实 `ContextRefresher.refresh()`，随后旧 `seq=9` 请求被忽略；最终修正后有效请求的 `host_session` 也保持为空，见下节。

### 未验证限制
- 未在真实 OpenIDEA 会话中安装 0.8.0 包或实拍 UI 前后截图：本机 OpenIDEA 0.1.61 启动器仅提供打开项目/diff 的 CLI 参数，使用固定的 `%APPDATA%\ai.l0ng.openidea` 与 `%LOCALAPPDATA%\ai.l0ng.openidea` 用户目录，未发现可用于完全隔离配置的命令行开关或环境变量；为遵守“不动真实用户 IDE”的要求未启动 GUI 或写入用户插件目录。
- 未在真实 Spring Boot 应用中验证完整 Debug 调试器会话、断点保持与打包 Fat Jar 链路；Spring 刷新仅用本地依赖的最小上下文验证。

### 最终构建与交付
- 最终 `build.ps1`（`$ProgressPreference='SilentlyContinue'`，PATH 含 `C:\Users\admin\.cargo\bin`、`D:\dev\Jdk17\bin`）退出码 0；内置 `cargo test --locked` **65 passed; 0 failed**；解包到 `target/verify-0.8.0-final` 共 11 个条目，`plugin.toml` 为 `id=local.jrebel-integration, name=Echo Hot Reload, version=0.8.0, engines.openidea=^1.23`。
- 最终产物：`release/echo-hot-reload-0.8.0.oiplugin` **285,116 字节**，SHA-256 `cfbab92cddb86d055bee05503059e0eb7e9fe5bd43e59a7724116fe2286a32f7`；`release/echo-agent-0.8.0.jar` **16,013 字节**，SHA-256 `f8b8c92f8ad5dc0e001e77837155bd02c75e423aba5afd93cb60de1ceb7257f8`（与包内 `dist/echo-agent.jar`、`dist/echo-agent.jar`、`agent/dist/echo-agent.jar` 字节哈希一致）；包内 `dist/plugin.wasm` 607,670 字节，SHA-256 `9e4bbbe9d11211812d39427019017e31a219d09a58c6e95f353fd8ef4fdc11e9`。
- 旧产物保留：`release/echo-jrebel-0.7.0.oiplugin` 243,861 字节 SHA-256 `b32fe34db64982956ef941960bee254e2f6976f9298d08d62ad1eaa4971ad094`、`release/echo-agent.jar` 12,247 字节 SHA-256 `e057eeb267558cdd45be8d5aa1b2226673eabc5dfa63207112a85c0db7b08543` 均未变。
- outputs 交付复制：尝试 `Copy-Item` / `Set-Content` / `apply_patch` 写入 `C:\Users\admin\Documents\Codex\2026-12-18\c-users-admin-documents-deepseek-harness\outputs` 均被当前 DSH `workspace-write` 沙箱拒绝（`Access to the path ... is denied` / `[sandbox: file access denied under workspace-write mode]`），该目录不在可写工作区内，复制未完成；源文件保留在 `release/` 下。

## 0.8.0 最终修正：禁止从手动刷新推导自动授权（2026-12-18）

### 修正内容
- 备份：改动前状态备份到 `target/backup-before-0.8.0-final-fix-20261218-103139`（含 `src`、`agent/src`、`README.md`、`VERIFICATION.md`、`build.ps1`、`plugin.toml`、`dist` 与旧版两件 0.8.0 产物）；未提交、未推送、未安装、未操作数据库。
- 插件：`src/redefined.rs` 删除 `reliable_agent` 自动匹配与自动写请求分支；debug 成功重定义事件一律只记录“仅 JVM 已更新”、保存历史并弹出手动刷新入口，不生成 `refresh-request.json`，即使 `status.json.host_session` 与事件 `session` 相同也不自动授权。手动刷新仍只读取当前 `status.json` 的 Agent UUID，保留 UUID+seq 校验与回执反馈。`src/lib.rs` 同步事件通知测试。
- Agent：`agent/src/main/java/dev/echo/agent/EchoAgent.java` 从 `RefreshRequest` 与解析逻辑中移除 `session` 持久化，`status.json.host_session` 固定输出空字符串；保留目标 UUID 校验、严格递增 `seq` 去重与手动刷新回执。独立 Echo（reload）模式逻辑未变。
- 文档与验收脚本：`README.md` 删除“自动刷新/可信会话绑定”，改为“事件仅记录 JVM 已更新 + 手动刷新当前 Agent”；`target/acceptance-spring-refresh/run.ps1` 断言有效请求的 `host_session` 为空。

### 自动化与最终包验收
- Rust：`cargo test --locked` → **65 passed; 0 failed**；新增/改写测试覆盖“同 `host_session` 事件不自动写请求”（`same_host_session_event_never_auto_writes_request_and_manual_refresh_keeps_uuid_seq_feedback`）、“手动刷新后同 session 事件仍不自动写请求”、“事件通知仅提示手动刷新”（`success_event_only_notifies_jvm_updated_and_never_auto_writes_request`）及手动 UUID+seq 回执。
- Java：`javac --release 8` 编译 `EchoAgent.java` + `EchoAgentReliabilityTest.java` 到 `target/acceptance-java-test/classes`，`java -Decho.test.dir=target/acceptance-java-test -cp ... dev.echo.agent.EchoAgentReliabilityTest` → `EchoAgentReliabilityTest: 2 scenarios passed`；有效请求 `session=dbg` 后 `status.json.host_session` 仍为 `""`。
- 完整构建：`build.ps1` 退出码 0；包内 11 个条目，`release/echo-hot-reload-0.8.0.oiplugin` 与 `release/echo-agent-0.8.0.jar` 由最终脚本生成；旧产物 `release/echo-jrebel-0.7.0.oiplugin` 与 `release/echo-agent.jar` 哈希未变。
- 最终包 jar 重测（解包到 `target/verify-0.8.0-final` 后实际使用包内 `dist/echo-agent.jar`）：同进程改值 `VALUE=1 -> VALUE=2`、`reload_count=1`、会话 UUID 不变；双 JVM 锁冲突 `LOCK_CONFLICT` 且 `status.json` 字节未变；真实 Spring `ContextRefresher.refresh()` 调用 `REFRESH_CALL=1`、`state=refreshed`、残留/错误目标/旧 seq 均按预期处理且 `host_session=''`。
- 最终包哈希：构建后记录在仓库 `VERIFICATION.md` 文末“最终产物”（包内文档不写自身哈希以免自引用）。

### 最终产物
- 最终 `release/echo-hot-reload-0.8.0.oiplugin` **282,275 字节**，SHA-256 `e45a5f0e6f41c27ec04758e9b3513112f1035f31af7a7a1962cae5dcd2750c3c`。
- 最终 `release/echo-agent-0.8.0.jar` **15,767 字节**，SHA-256 `4fa70c0dcbf10460f04ee7ac29107bdcbedbe80a584d2e8dee3a583b80532c45`（与包内 `dist/echo-agent.jar`、仓库 `dist/echo-agent.jar` 一致）。
- 包内 `dist/plugin.wasm` **604,833 字节**，SHA-256 `bdb6aaaa27519ef0751b95f2281675545cf929e07f774657a0d905bb0bf22435`（与仓库 `dist/plugin.wasm` 一致）；解包共 11 个条目。
- 最终包重测：同进程 PID `12760` `VALUE=1 -> VALUE=2`、`reload_count=1`、会话 `cacf96d9-1106-48a6-9f1c-003a324a6a95` 不变；双锁 `LOCK_CONFLICT` 且 `status.json` 未变；真实 Spring `state=refreshed`、`REFRESH_CALL=1`、`host_session=''`、残留/错误目标/旧 seq 均被忽略或拒绝。
- 旧产物保留：`release/echo-jrebel-0.7.0.oiplugin` 243,861 字节 SHA-256 `b32fe34db64982956ef941960bee254e2f6976f9298d08d62ad1eaa4971ad094`；`release/echo-agent.jar` 12,247 字节 SHA-256 `e057eeb267558cdd45be8d5aa1b2226673eabc5dfa63207112a85c0db7b08543`，均未变化。

## 0.8.1 预览版：工具栏图标、Debug 状态与旧协议保护（2026-12-18）

- 改动前备份：`target/backup-before-0.8.1-20261218-104805`（含改动前 `src`、`agent/src`、`agent/build.ps1`、`build.ps1`、`Cargo.toml/lock`、`plugin.toml`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`dist`、`release`；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库）。
- 宿主能力核实（只读 `target/openidea-src`，未修改宿主）：`src/workbench/ContributedToolbar.tsx` 用 `actions.get(i.action)?.icon ?? i.icon ?? "plugin"` 渲染 `IconButton`；`src/features/plugins/corePoints.tsx` 的 `CommandDecl` 支持 `.svg` 图标，经后端 `pluginsBackend().assets(pluginId, "commandIcon/<id>")` 注册为 `pluginIconName` 图标；`crates/ide-host/src/plugins/points.rs` 第 59-64 行对以 `.svg` 结尾的 `contributes.commands.icon` 调用 `icons::read_icon` 做路径校验、大小限制与 SVG 清洗并生成 `commandIcon/<id>` 资产。因此本版按后端支持 SVG 实现，而非内置名回退。
- 图标与 manifest：新增 `icons/run.svg`（绿底 `#15803D` 白三角）、`icons/compile.svg`（蓝底 `#1D4ED8` 白锤）、`icons/auto-toggle.svg`（紫底 `#6D28D9` 白闪电），均为 `viewBox="0 0 16 16"`、圆角矩形铺满图标区；`plugin.toml` 对应命令 `icon` 改为三个不同 SVG 路径，命令列表、标题与提示框保持不变；`build.ps1` 把 `icons` 加入打包列表；版本 0.8.1 同步 `plugin.toml` / `Cargo.toml` / `Cargo.lock`。
- Debug 状态（`src/redefined.rs`、`src/lib.rs`、`src/auto.rs`）：新 `status.json` 为 Running 时覆盖历史“无 Agent/已停止”原因（`effective_not_refreshed` / `feedback`）；`RunStarted`/`RunExited`、`files-changed` 中 `.echo-agent/status.json` 变化与 `java-classes-redefined` 事件后刷新 `modules` 视图；面板状态卡新增「刷新状态」轻量按钮，只刷新视图、不清除已有提示；`RefreshFeedback::labeled` 合并“无 Agent：/错误：”重复前缀；模块区改为 `<details class="module-fold" open>` 可折叠，≤8 个模块不渲染隐藏的展开按钮，编译按钮占满整行。
- 旧 refresh-only 协议保护：`probe_agent` 检查 `status.json` 同时具备字符串 `request_target` 与数值/字符串 `request_seq` 回执字段；旧 Agent 缺字段时 `refresh_current_agent` 直接返回错误，不写 `refresh-request.json`，不修改 `echoAgentJar` 设置，并在面板/通知中提示清空 `echoAgentJar` 切换到内置 Echo Agent 后重启；事件路径的 `not_refreshed_reason` 与详情状态同步提示。
- Rust 回归测试：`cargo test --locked` → **71 passed; 0 failed**（新增 6 项：manifest/SVG 图标与打包校验、RunStarted/RunExited/status 文件/手动刷新视图、模块长列表折叠按钮、旧协议拒绝请求且保留设置、新 status 优先于历史停止原因、无 Agent 标签去重；更新内嵌 Agent 版本断言为 0.8.1）。
- 完整构建：`powershell.exe -NoProfile -ExecutionPolicy Bypass -Command '$ProgressPreference="SilentlyContinue"; & ".\build.ps1"'`（PATH 含 `C:\Users\admin\.cargo\bin`、`D:\dev\Jdk17\bin`）退出码 0；脚本内 `cargo test --locked` 71 passed、0 failed，wasm 构建成功，产出 `release/echo-hot-reload-0.8.1.oiplugin`、`release/echo-agent-0.8.1.jar`、`dist/plugin.wasm`、`dist/echo-agent.jar`。首次 `build.ps1` 因旧 `agent/dist/echo-agent.jar` 文件权限无法覆盖，已将该旧构建输出移动到 `target/backup-before-0.8.1-20261218-104805/agent-dist-old` 后重新构建成功；直接运行 `powershell -File build.ps1` 在无交互沙箱下 `Compress-Archive` 的 `Write-Progress` 会报控制台缓冲区访问拒绝，本次在同一进程设置 `$ProgressPreference='SilentlyContinue'` 后执行成功。
- 新包校验（解包到 `target/verify-0.8.1`，共 14 个条目）：manifest `id=local.jrebel-integration`、`name=Echo Hot Reload`、`version=0.8.1`、`engines.openidea=^1.23`、`wasm=dist/plugin.wasm`、保留 `on-event:java-classes-redefined`；run/compile/auto-toggle 三个命令图标分别为 `icons/run.svg`、`icons/compile.svg`、`icons/auto-toggle.svg`，包内三个 SVG 与仓库文件 SHA-256 完全一致；包内 `dist/plugin.wasm` 610,187 B SHA-256 `b5a0ddcf9272502a30e031b393fb0447eff6a92011613fe7c45736e915d2b08c`、`dist/echo-agent.jar` 15,767 B SHA-256 `197ab3ba122567c05832b10b085acb0c85e7e36425cb7d6936d7018d8cb0749d`，均与仓库 `dist/` 一致。
- 新产物哈希：`release/echo-hot-reload-0.8.1.oiplugin` **287,468 B** SHA-256 `5c83b404059aea6ce09ca4ebde5a46e74d64eecf88080da43ae6d95562179684`；`release/echo-agent-0.8.1.jar` **15,767 B** SHA-256 `197ab3ba122567c05832b10b085acb0c85e7e36425cb7d6936d7018d8cb0749d`。
- 旧产物保留（哈希未变）：`release/echo-hot-reload-0.8.0.oiplugin` 282,275 B `e45a5f0e6f41c27ec04758e9b3513112f1035f31af7a7a1962cae5dcd2750c3c`；`release/echo-agent-0.8.0.jar` 15,767 B `4fa70c0dcbf10460f04ee7ac29107bdcbedbe80a584d2e8dee3a583b80532c45`；`release/echo-jrebel-0.7.0.oiplugin` 243,861 B `b32fe34db64982956ef941960bee254e2f6976f9298d08d62ad1eaa4971ad094`；`release/echo-agent.jar` 12,247 B `e057eeb267558cdd45be8d5aa1b2226673eabc5dfa63207112a85c0db7b08543`。
- 图标离线渲染限制：尝试用无头 Edge（`msedge --headless=new --screenshot`）把三个 SVG 组合渲染为 PNG，因当前 Windows 沙箱拒绝进程访问（crashpad `OpenProcess: 拒绝访问 (0x5)`）两次均未生成截图；未伪造宿主实拍。已完成的验证为仓库测试中的 SVG 结构/配色/形状断言、宿主后端清洗白名单字段核对，以及解包后图标文件与 manifest 路径一致性检查。
- 未验证：未在真实 OpenIDEA `^1.23` 会话中安装 0.8.1 包，未做真实宿主实拍截图或 GUI 联调；图标仅按宿主后端 SVG 清洗规则与离线 SVG 结构/渲染检查验证。

## 0.8.2 预览版：顶部按钮点击交互与面板忙态（2026-12-18）

- 改动前备份：`target/backup-before-0.8.2-20261218-111423`（含改动前 `src`、`agent`、`build.ps1`、`Cargo.toml/lock`、`plugin.toml`、`icons`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`docs`、`dist`、`release`；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库）。旧 `release/` 全部历史产物与备份逐文件 SHA-256 对比均未变化。
- 宿主与 SDK 核对（只读 `target/openidea-src`，未修改宿主）：`crates/ide-host/src/plugins/points.rs` 第 19-33 行 `CommandDecl` 仅有 `id/title/icon/category/when/hidden`，第 59-64 行把 `.svg` 注册为静态 `commandIcon/<id>` 资产；`crates/ide-host/src/plugins/ui_points.rs` 第 247-260 行 `mainToolbar` 菜单只声明 `menu/command/when/submenu`，第 456-530 行状态栏项支持动态 `text/tooltip/command`。本快照 `target/openidea-src` 不含 `ContributedToolbar.tsx` 等宿主前端源码（`glob **/ContributedToolbar*` 无结果），且插件 SDK 没有 mainToolbar 按钮按压/悬停/开关态定制字段；按任务约束不改宿主、不依赖被过滤脚本，保留三枚彩色 SVG 图标不变，改由原生状态栏、面板即时刷新和必要短通知承载点击反馈。
- 交互实现（`src/auto.rs`、`src/lib.rs`）：状态新增 `pending_run` / `last_run_ok` / `last_compile_ok` / `compile_requested`（旧存储缺字段时默认兼容）；运行请求先落盘占位再调用 `host::start_run("app")`，`RunStarted`/`RunExited` 结算并清除，失败/被停止后回落并可重试；编译进行中忽略重复手动点击（不再排额外后续编译），失败/结束后恢复可点；自动编译每次切换立即把真实「自动开/关」写入原生状态栏、持久化面板提示并刷新 modules 视图，不额外调用通知；状态栏文本即使已有上次成功时间也始终显示开关状态。
- 面板（`src/lib.rs`）：run/compile 按钮按 `auto::view_activity` 输出 `busy`、`disabled`、`aria-busy`、启动中/运行中/打包中/编译中标签，auto-toggle 输出真实 `aria-pressed` 与忙态；新增 `:active`、`:disabled`、`button.busy::after` 旋转指示与 `prefers-reduced-motion:reduce` 降动效规则，全部使用主题变量；点击 run/compile 先进入本地忙态再发消息。保留原有 debug 安全规则（`redefined.rs` 不自动写刷新请求、旧协议拒绝发送等未改）。
- 构建脚本（`build.ps1`、`src/echo.rs`）：Agent 源码不变，构建改为用 `javac --release 8` + `jar cfm` 输出到 `target/agent-build/` 并写入 `dist/echo-agent.jar`，wasm 通过 `include_bytes!("../dist/echo-agent.jar")` 内嵌；避免写入权限受限的旧 `agent/dist/echo-agent.jar`，未修改 `agent/` 下任何文件。
- Rust 回归测试：`cargo test --locked` → **75 passed; 0 failed**。新增 `run_command_blocks_rapid_double_click_and_allows_retry_after_failure`、`manual_compile_double_click_blocks_concurrency_and_failure_allows_retry`、`auto_toggle_updates_real_switch_state_every_click_without_duplicate_notifications`、`panel_buttons_expose_busy_state_and_accessible_motion_safe_styles`；覆盖三命令、快速双击、失败重试、状态回落、自动切换与面板状态/动效 CSS。
- 完整构建：`build.ps1` 退出码 0（内含 `cargo test --locked` 75 passed、release wasm 构建成功），产出 `release/echo-hot-reload-0.8.2.oiplugin`、`release/echo-agent-0.8.2.jar`、`dist/plugin.wasm`、`dist/echo-agent.jar`。
- 新包校验（解包到 `target/verify-0.8.2`，共 14 个条目）：manifest `id=local.jrebel-integration`、`name=Echo Hot Reload`、`version=0.8.2`、`engines.openidea=^1.23`、`wasm=dist/plugin.wasm`、保留 `on-event:java-classes-redefined` 与三个图标路径；包内 `dist/plugin.wasm`、`dist/echo-agent.jar`、三枚 `icons/*.svg` 与仓库文件 SHA-256 逐项一致。
- 未验证与截图限制：本轮未在真实 OpenIDEA `^1.23` 会话安装 0.8.2，未做真实宿主 GUI 联调与同尺寸实拍截图；`target/openidea-src` 仅含后端 crates、无前端渲染源码，且本机无法在不污染真实用户 `%APPDATA%` 的前提下启动隔离 GUI（延续 0.8.0 记录），因此不伪造宿主实拍，仅提供自动化渲染断言、解包哈希与宿主/SDK 源码核对证据。

### 0.8.2 最终产物（构建与解包核对后记录）

- `release/echo-hot-reload-0.8.2.oiplugin`：**294,739 B**，SHA-256 `d16723c66ac00e2227e528baa21b708db5e33f144898de01a232c3f0d6f52a64`；解包 14 个条目。
- `release/echo-agent-0.8.2.jar`：**15,767 B**，SHA-256 `c522fcbf0082f2d47dddc0d704417b6d3a90daaf1fb36cf1186709964f690f9a`。
- `dist/plugin.wasm`：**621,882 B**，SHA-256 `a6199f00698c300392557fc1117f42bb1d8cc32f7f68393bf143e22208e85762`；`dist/echo-agent.jar`：**15,767 B**，SHA-256 `c522fcbf0082f2d47dddc0d704417b6d3a90daaf1fb36cf1186709964f690f9a`，均与包内文件一致。
- 三枚图标哈希未变：`icons/run.svg` 274 B `cf27b71028d97e61feea49cfb87b53c5889b30c15110bf79ad48d41675a407b2`；`icons/compile.svg` 328 B `079eb41d2dc699d19e763f0cd933ae47c0098f3e47e4d90ac03f791621f2d9e0`；`icons/auto-toggle.svg` 236 B `69ec0841b66a226488ad88101834b6bc7434039d8c0908a59cf87f183f5b5814`。
- 旧产物保留（与备份对比字节未变）：`release/echo-hot-reload-0.8.1.oiplugin` 288,289 B `91ff6a3de53f576f55dc9d7337e5bcd707d8bfea798df3a81d0a5b926475db67`；`release/echo-agent-0.8.1.jar` 15,767 B `6c27aa50c9852a1136cb84d44ba8598c47a14638cf42f8697c936e5f6567ad5a`；`release/echo-hot-reload-0.8.0.oiplugin` 282,275 B `e45a5f0e6f41c27ec04758e9b3513112f1035f31af7a7a1962cae5dcd2750c3c`；`release/echo-agent-0.8.0.jar` 15,767 B `4fa70c0dcbf10460f04ee7ac29107bdcbedbe80a584d2e8dee3a583b80532c45`；`release/echo-jrebel-0.7.0.oiplugin` 243,861 B `b32fe34db64982956ef941960bee254e2f6976f9298d08d62ad1eaa4971ad094`；`release/echo-agent.jar` 12,247 B `e057eeb267558cdd45be8d5aa1b2226673eabc5dfa63207112a85c0db7b08543`。

## 0.8.3 预览版：交互质量专项（2026-12-18）

- 改动前备份：`target/backup-before-0.8.3-20261218-112335`（含改动前 `src`、`docs`、`dist`、`release`、`icons`、`plugin.toml`、`Cargo.toml/lock`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`build.ps1`、`git-status.txt`、`git-diff.txt`、`release-hashes-before.txt`；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库）。
- 宿主与 SDK 复核（只读 `target/evidence-0.8.1`、`git -C target/openidea-src show HEAD:src/workbench/ContributedToolbar.tsx` 与 `target/openidea-src`）：`ContributedToolbar.tsx` 仍只按 `actions.get(i.action)?.icon ?? i.icon ?? "plugin"` 渲染静态 `IconButton`，`CommandDecl` 仅有 `id/title/icon/category/when/hidden`；`points.rs` 把 `.svg` 注册为静态 `commandIcon/<id>` 资产；`ui_points.rs` 的 `StatusDecl` 支持动态 `text/tooltip/command`，状态栏运行时可 `set_window_status_item`/`set_status_item`。因此保留三枚静态彩色 SVG 图标不变，实时状态由原生状态栏、tooltip 与面板承载；本轮未修改宿主与 SDK。
- 交互与状态修复（`src/auto.rs`、`src/lib.rs`）：
  - 状态栏 `text` 紧凑显示真实自动开关、当前动作与 `编译完成 <耗时>` 或 `编译失败`（`State.last_compile_ms` 持久化，旧存储缺字段默认兼容），完整时间/上次成功时间/运行与编译详情放 `tooltip`；`plugin.toml` 静态初值同步为 `Echo Hot Reload: 自动开`；插件 `activate` 用上次项目状态恢复全局状态栏，面板 `render` 也会同步状态，避免重载后停在静态「关」。
  - 普通成功编译/打包不再调用 `host::notify(Info, ...)`（仅保留状态栏、tooltip 与面板提示），失败/警告仍保留带动作按钮的通知。
  - 请求状态持久化：`compile_started_at` 在请求受理时落盘、`RunStarted("compile")` 可在插件重载丢失 id 后接管 `compile_requested` 并结算；`RunExited` 严格按 `config` + 被跟踪 id 匹配，其他配置或其他运行实例退出不再误清编译/运行/打包状态；`RunStarted("app")` 不覆盖已在运行的 app，也不清掉不匹配的 `pending_run`；宿主拒绝启动（含打包完成后的自动启动 app）清除占位、记录失败并给出可重试入口。
  - 手动「重新同步」入口 `resync-state`：不猜测性自动解锁；只在用户点击时清除本地卡住的 `pending_run`/`compile_requested`/`running`/`package_running`/`app_running`/`start_after_package`/`dirty_at` 并重读状态，不调用 `stop_run`、不终止任何进程，保留 `enabled`、`jar_stale` 与既有编译耗时/结果；「刷新状态」仍只轻量重读并保留已有提示。
  - 面板 `auto-toggle` 点击即进入 `busy`/`aria-busy`/「处理中」并防重复触发；所有 `[data-action]` 按钮支持 Enter/Space 键盘激活（`preventDefault` 防与原生 click 双触发），保留 hover/active/focus-visible/`aria-busy` 与 `prefers-reduced-motion`。
  - 保留 debug 手动 Spring 刷新、旧 refresh-only 协议拒绝发送且不改设置、三枚静态 SVG 图标与全部历史产物。
- Rust 回归测试：`cargo test --locked` → **85 passed; 0 failed**（新增 10 项：`compile_started_after_reload_adopts_request_and_reports_duration_without_success_popup`、`unrelated_run_events_never_clear_tracked_compile_app_or_package_state`、`host_refusing_compile_clears_request_and_shows_failure_without_stuck_busy`、`manual_resync_clears_stuck_busy_without_stopping_processes_or_losing_history`、`status_bar_shows_compact_auto_switch_compile_result_and_details_in_tooltip`、`autostart_refusal_reports_error_and_leaves_no_stuck_busy_state`、`activation_restores_status_bar_from_last_known_project_instead_of_static_off`、`run_command_host_refusal_clears_pending_and_panel_is_retryable`、`panel_resync_entry_and_auto_toggle_keyboard_click_feedback_are_rendered`、`render_real_panel_html_to_target_ui_check_for_offline_verification`）。
- 真实 render 与离线点测：`render_real_panel_html_to_target_ui_check_for_offline_verification` 用实际 `Integration::render` 生成 `target/ui-check/panel.html`（18,515 B，自动开 + 编译完成 2.3s + 重新同步）与 `target/ui-check/panel-failed.html`（18,457 B，自动关 + 编译失败）；离线点测脚本保留在 `target/ui-check/offline-click.mjs`（覆盖鼠标点击 auto-toggle、键盘 Enter 激活 auto-toggle 与 resync-state）。尝试无头 Chrome（`--headless=new --dump-dom`）被当前沙箱拒绝（`Access is denied.`），尝试 `ego-browser` 离线脚本返回 `Failed to connect to ego_cli bootstrap`（沙箱限制，未升级权限），因此真实浏览器点测**未执行**，HTML 与脚本保留供独立验证。
- 未验证限制：未在真实 OpenIDEA `^1.23` 会话安装 0.8.3 或做宿主 GUI 实拍；离线 HTML 的真实浏览器点击未执行；「重新同步」依赖用户确认 Run 窗口，无法查询宿主活跃 run 列表的 SDK 限制未变。

### 0.8.3 最终产物（构建与解包核对后记录）

- 完整构建：`powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\build.ps1` 退出码 **0**（脚本内 `cargo test --locked` **85 passed; 0 failed**，release wasm 构建成功），日志 `target/build-0.8.3.log`；构建前因旧 `dist/echo-agent.jar` 的 Windows 文件权限不允许覆盖，将原 `dist` 移入 `target/backup-before-0.8.3-20261218-112335/dist-original-locked`，并从备份恢复 `dist` 后完成构建，历史 `release` 产物未改动。
- 新包校验（解包到 `target/verify-0.8.3`，共 **14** 个条目）：manifest `id=local.jrebel-integration`、`name=Echo Hot Reload`、`version=0.8.3`、`engines.openidea=^1.23`、`wasm=dist/plugin.wasm`、保留 `on-event:java-classes-redefined` 与 `icons/run.svg`、`icons/compile.svg`、`icons/auto-toggle.svg` 三个静态图标路径；包内 `dist/plugin.wasm`、`dist/echo-agent.jar`、三枚 `icons/*.svg` 与仓库文件 SHA-256 逐项一致。
- `release/echo-hot-reload-0.8.3.oiplugin`：**301,866 B**，SHA-256 `32f536e5e7e7365165bddd6db1e328605be8a3de43c19c0ed63c110f0e5c12d9`。
- `release/echo-agent-0.8.3.jar`：**15,767 B**，SHA-256 `cf643dbaa2335b1bde02355493259d552d022d3aff728bde702589418a0aba45`（与仓库 `dist/echo-agent.jar`、包内 `dist/echo-agent.jar` 一致）。
- `dist/plugin.wasm`：**632,317 B**，SHA-256 `75a3a1b90b42affd0803dbea2ccd3099fbfe7e6fad2b79b910a9536566646407`（与包内 `dist/plugin.wasm` 一致）。
- 三枚静态图标哈希未变：`icons/run.svg` 274 B `cf27b71028d97e61feea49cfb87b53c5889b30c15110bf79ad48d41675a407b2`；`icons/compile.svg` 328 B `079eb41d2dc699d19e763f0cd933ae47c0098f3e47e4d90ac03f791621f2d9e0`；`icons/auto-toggle.svg` 236 B `69ec0841b66a226488ad88101834b6bc7434039d8c0908a59cf87f183f5b5814`。
- 旧产物保留（与构建前哈希对比未变）：`release/echo-hot-reload-0.8.2.oiplugin` 294,739 B `d16723c66ac00e2227e528baa21b708db5e33f144898de01a232c3f0d6f52a64`；`release/echo-agent-0.8.2.jar` 15,767 B `c522fcbf0082f2d47dddc0d704417b6d3a90daaf1fb36cf1186709964f690f9a`；`release/echo-hot-reload-0.8.1.oiplugin` 288,289 B `91ff6a3de53f576f55dc9d7337e5bcd707d8bfea798df3a81d0a5b926475db67`；`release/echo-agent-0.8.1.jar` 15,767 B `6c27aa50c9852a1136cb84d44ba8598c47a14638cf42f8697c936e5f6567ad5a`；`release/echo-hot-reload-0.8.0.oiplugin` 282,275 B `e45a5f0e6f41c27ec04758e9b3513112f1035f31af7a7a1962cae5dcd2750c3c`；`release/echo-agent-0.8.0.jar` 15,767 B `4fa70c0dcbf10460f04ee7ac29107bdcbedbe80a584d2e8dee3a583b80532c45`；`release/echo-jrebel-0.7.0.oiplugin` 243,861 B `b32fe34db64982956ef941960bee254e2f6976f9298d08d62ad1eaa4971ad094`；`release/echo-agent.jar` 12,247 B `e057eeb267558cdd45be8d5aa1b2226673eabc5dfa63207112a85c0db7b08543`。
- 离线 HTML 产物哈希：`target/ui-check/panel.html` 18,515 B `372f6f51382a529d777d55e3032036fe35b96d58928b0524a0794eb74e7acaf3`；`target/ui-check/panel-failed.html` 18,457 B `e0c3427bbccfae68c1af44fc74726cf3bb2ceae1e320e30e4577019ca77dbbae`。

## 0.8.4 预览版：顶部三按钮状态化（2026-12-18）

- 改动前备份：`target/backup-before-0.8.4-20261218-114221`（含改动前 `src`、`docs`、`dist`、`release`、`icons`、`plugin.toml`、`Cargo.toml/lock`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`build.ps1`、`release-hashes-before.txt`；沙箱下 `git status/diff` 进程无法建立本地管道，未提交、未推送、未部署、未操作数据库）。
- 宿主与 SDK 证据（只读 `target/openidea-evidence`）：`src__platform__context.ts` 的 tokenizer 允许键名含 `.`/`-`，比较值区分字符串、布尔与数字，未定义键严格不等于 true/false；`src__workbench__ContributedToolbar.tsx` 按 `useMenuSlotItems` + `evaluateWhen(i.when, whenContext)` 过滤后渲染 `IconButton`，图标/标题取自 action；`src__features__plugins__runtimeUi.tsx` 把 `set-context` 映射为 `plugin.<plugin-id>.<key>` 并解析 JSON 值；`sdk__rust__openidea-plugin__src__host.rs` 提供 `set_context(key, ContextValue::{Flag,Number,Text})`，`wit__host.wit` 明确 `set-context` 无需额外 capability 且值类型为 flag/number/text；`crates__ide-host__src__plugins__points.rs` 的 `CommandDecl` 支持 `icon`、`when`、`hidden`（API 1.22），`ui_points.rs` 校验 mainToolbar 菜单与 `when` 语法；`crates__ide-extension__src__manifest.rs` 支持 `on-startup-finished` 激活。本轮未修改宿主与 SDK。
- 实现（`plugin.toml`、`src/lib.rs`、`src/auto.rs`、`icons/*.svg`）：
  - `plugin.toml` 升级 0.8.4，`activation` 增加 `on-startup-finished`；新增 10 个 `hidden = true` 状态变体命令（运行 3、编译 4、自动编译 3），原命令 `run`/`compile`/`auto-toggle` 的 ID、标题、图标、可见性保持；mainToolbar 仅声明这 10 个互斥 `when` 项，按运行→编译→自动编译分组排列，缺省兜底为 `run-idle` / `compile-idle` / `auto-toggle-unknown`，自动未知态不误报关闭。
  - `src/auto.rs` 新增 `publish_context`：`run-state`（idle/preparing/running）、`compile-state`（idle/compiling/ok/failed）、`auto-enabled`（布尔 flag）；`status()` 与 `restore_global_status()` 同步状态栏和上下文，`reset()` 同步重置后的状态；启动恢复、切换、运行/编译始末失败、重置与重新同步均覆盖。
  - `src/lib.rs` 的 `run_command` 将 10 个变体命令 ID 归一化后复用原 handler，不改变运行语义与安全限制；新增 7 枚 16×16 状态 SVG，原 `run.svg`/`compile.svg`/`auto-toggle.svg` 字节未变。
- Rust 回归测试：`cargo test --locked` → **87 passed; 0 failed**（新增 `manifest_declares_hidden_state_variants_and_startup_context_activation`、`toolbar_context_tracks_run_compile_auto_states_and_variant_clicks`，覆盖变体点击、未定义/布尔值/连字符命名空间 manifest 约束与运行/编译/自动编译状态转换）。
- 宿主求值器验收：`python target/ui-check/extract-toolbar-manifest.py plugin.toml target/ui-check/manifest-mainmenu-0.8.4.json` 后运行 `node target/ui-check/verify-toolbar-when.mjs ...`，直接执行 `target/openidea-evidence/src__platform__context.ts` 原 `evaluateWhen` 逻辑（仅剥离类型并替换 zustand 为内存 shim），对打包后 manifest 验证 **618** 组缺省/未定义/布尔/非法类型/三键组合，全部恰好 3 个正确顺序按钮，`failed: 0`，常量为 `defaultButtons: ["run-idle","compile-idle","auto-toggle-unknown"]`、`defaultAutoUnknownNotOff: true`、`hiddenVariants: true`；结果保存在 `target/ui-check/toolbar-when-result.json`。
- 预览 HTML：`node target/ui-check/build-toolbar-preview.mjs ...` 用真实 `icons/*.svg` 生成 `target/ui-check/toolbar-states-0.8.4.html`（15,319 B，统一 16×16，覆盖运行/编译/自动全部 9 类状态）；真实浏览器点测未执行（沿用沙箱限制，保留 HTML 供主人验证）。
- 未验证限制：未在真实 OpenIDEA `^1.23` 会话安装 0.8.4 或做宿主 GUI 实拍；宿主 context 求值器为离线执行原前端逻辑，真实窗口焦点/自定义主工具栏布局仍以宿主为准。

### 0.8.4 最终产物（构建与解包核对后记录）

- 完整构建：`powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\build.ps1` 退出码 **0**（脚本内 `cargo test --locked` **87 passed; 0 failed**，release wasm 构建成功）。旧 `dist/echo-agent.jar` 仍带只读权限不允许 jar 覆盖，按 0.8.3 同样处理：将原 `dist` 整体移入 `target/backup-before-0.8.4-20261218-114221/dist-original-locked`，从改动前备份 `dist` 恢复后构建成功；历史 `release` 未改动。
- 新包校验（解包到 `target/verify-0.8.4`，共 **21** 个条目）：manifest `id=local.jrebel-integration`、`name=Echo Hot Reload`、`version=0.8.4`、`engines.openidea=^1.23`、`wasm=dist/plugin.wasm`、`activation` 含 `on-startup-finished`，含 10 个 `icons/*.svg`（原 3 + 新 7）；包内 `plugin.toml`、`dist/plugin.wasm`、`dist/echo-agent.jar`、`dist/OPENIDEA-SDK-LICENSE` 与全部 `icons/*.svg` 的 SHA-256 与仓库文件逐项一致。
- `release/echo-hot-reload-0.8.4.oiplugin`：**309,267 B**，SHA-256 `4e969bb00f2566b310bd8de53decb91e4ce1e4ee59509af15a7bbf8f42c16e2d`。
- `release/echo-agent-0.8.4.jar`：**15,767 B**，SHA-256 `b0a6a468fdb9748a8c431a6e11760c78e3290e472f65bde856d966af4622da5d`（与仓库 `dist/echo-agent.jar`、包内 `dist/echo-agent.jar` 一致）。
- `dist/plugin.wasm`：**635,374 B**，SHA-256 `1d12b2a64467b19c8f7afb481c270dfc754451ebda9f63be4151282284970145`（与包内 `dist/plugin.wasm` 一致）。
- 包内 `plugin.toml`（`target/verify-0.8.4/plugin.toml`）SHA-256 `a30000776ead83b143e5a22d5888c4bd885c0f21fc396f76793b3ad7aa2a65e3` 与仓库 `plugin.toml` 一致；用该包内 manifest 重新跑宿主 `context.ts` 求值器仍为 618 组通过、0 失败（`defaultButtons: ["run-idle","compile-idle","auto-toggle-unknown"]`、`defaultAutoUnknownNotOff: true`）。
- 图标：原三枚哈希未变（`run.svg` 274 B `cf27b710...75a407b2`、`compile.svg` 328 B `079eb41d...1621f2d9e0`、`auto-toggle.svg` 236 B `69ec0841...f5b5814`）；新图标 `run-preparing.svg` 259 B `dd0fb643...16cfae1c1`、`run-running.svg` 312 B `c18d7d1c...f3d441c`、`compile-compiling.svg` 259 B `dd0fb643...16cfae1c1`、`compile-ok.svg` 296 B `5dbd1db5...93ab1722`、`compile-failed.svg` 310 B `50e922d9...a4ba4e47`、`auto-toggle-off.svg` 338 B `c804bed4...10a452f1`、`auto-toggle-unknown.svg` 236 B `b427fbec...e92883`。
- 旧产物保留（与 `target/backup-before-0.8.4-20261218-114221/release-hashes-before.txt` 逐项对比未变）：`echo-hot-reload-0.8.3.oiplugin`、`echo-agent-0.8.3.jar`、0.8.2/0.8.1/0.8.0/0.7.0 与旧 `echo-agent.jar` 全部保持原哈希。
- UI 预览与求值结果：`target/ui-check/toolbar-states-0.8.4.html` 15,319 B SHA-256 `29584cd88d8d748ad0f072652402b4d1d2c36c5610dab3f6288986b5744eed52`；`target/ui-check/toolbar-when-result.json` 452 B SHA-256 `9e5ab02aea3d5786b8f142b7dc5ec8557d6bd86cb7f21d88a1e3d74714ba5d25`；`target/ui-check/manifest-mainmenu-0.8.4.json` 4,843 B SHA-256 `4e5ef13edc8b4acee73b23d9467a84487341a4da80548e0d51b40a9fb55ce78e`（由 `target/verify-0.8.4/plugin.toml` 提取）。

## 0.8.5 预览版：旧 refresh-only 协议收敛与可用性升级（2026-12-18）

- 改动前备份：`target/backup-before-0.8.5-20261218-114914`（含改动前 `src`、`docs`、`dist`、`release`、`icons`、`plugin.toml`、`Cargo.toml/lock`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`build.ps1` 与 `release-hashes-before.txt`；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库）。构建前因旧 `dist/echo-agent.jar` 拒绝覆盖，将原 `dist` 移入 `target/backup-before-0.8.5-20261218-114914/dist-original-locked`，从备份 `dist` 恢复后构建成功。
- 旧协议与按项目内置 Agent（`src/echo.rs`、`src/redefined.rs`、`src/lib.rs`、`plugin.toml`）：
  - `status.json` 缺少 `request_target` / `request_seq` 时判定 `Agent 版本过旧`；`refresh_current_agent` 继续拒绝写 `refresh-request.json`，不修改 `echoAgentJar`；debug 仅手动刷新、事件不自动写请求的规则不变。
  - 面板旧协议只显示「Agent 版本过旧」与「使用内置 Agent」动作，不渲染旧的长协议说明与「刷新 Spring」按钮；UUID 与原始错误收进折叠详情和「查看重载记录」输出。
  - 新增按项目 storage 键 `echo-builtin:<project>`：`use_builtin` 先释放并校验内置 Agent，再持久化当前项目偏好（失败返回错误、不假报成功），不改写全局 `echoAgentJar` 手选路径；`agent_jar` 优先级为「当前项目优先内置 > 手选路径 > 留空内置」；`restore_manual` 删除当前项目偏好恢复原设置；两个动作均明确提示需完全重载插件并重启服务，不自动重启。新增隐藏命令 `use-builtin-agent` / `restore-agent`。
- 面板与顶部状态（`src/lib.rs`、`src/auto.rs`）：运行按钮仅在准备启动（请求/打包）时 busy，稳定运行不再转圈且按钮禁用不重复触发；编译仅在编译中 busy；面板状态卡不再重复拼接「运行中」，运行提示缩短去重；复核启动、失败、自动开关切换与重载恢复后的状态栏和 `run-state` / `compile-state` / `auto-enabled` 上下文。
- Rust 回归测试：`cargo test --locked` → **90 passed; 0 failed**（新增 `builtin_preference_is_per_project_restorable_and_failure_is_not_success`、`legacy_agent_panel_shows_concise_action_and_builtin_preference_is_per_project`、`stable_running_is_not_busy_and_top_state_syncs_on_start_failure_toggle_and_reload`，并扩充旧协议拒绝请求与重载后上下文断言）。
- 真实 render HTML（`target/ui-check`）：旧协议 `panel-legacy-agent.html`、切换内置后 `panel-builtin-switched.html`，以及 `panel.html`、`panel-failed.html` 均由真实 `Integration::render` 生成。
- 宿主条件组合：用解包后 `target/verify-0.8.5/plugin.toml` 提取 `target/ui-check/manifest-mainmenu-0.8.5.json`，复用 `target/ui-check/verify-toolbar-when.mjs` 执行宿主 `context.ts` 原求值器：**618 组，failed: 0**，默认三按钮 `run-idle` / `compile-idle` / `auto-toggle-unknown`，`defaultAutoUnknownNotOff: true`，结果 `target/ui-check/toolbar-when-result-0.8.5.json`；`toolbar-states-0.8.5.html` 15,319 B。
- 真 JVM 验收（复用 `target/acceptance-jvm-reload` 与 `target/acceptance-spring-refresh` 临时项目，脚本 jar 指向最终包解包目录 `target/verify-0.8.5/dist/echo-agent.jar`，未使用旧包 jar）：
  - 同进程方法体重载 + 双进程锁：`LOCK_CONFLICT_OK status_unchanged=true`；`RELOAD_OK pid=38920 session=9baeed27-70f9-4be9-bc37-dc4328218b2c reload_count=1 VALUE=1->VALUE=2 same_process=true`。
  - refresh-only Spring 刷新：`STALE_OK host_session=''`、`WRONG_TARGET_OK state=refresh_failed`、`VALID_OK state=refreshed message=Spring refresh: 1 refreshed, 0 failed, 0 context(s) without refresh beans`、`OLD_SEQ_OK receipt unchanged`、`SPRING_REFRESH_OK REFRESH_CALL=1`。
- 未验证限制：未在真实 OpenIDEA `^1.23` 会话安装 0.8.5 或做宿主 GUI 实拍；离线 HTML 保留供独立验证，真实浏览器点击与隔离 GUI 受本机沙箱限制未执行。
- 最终产物哈希见仓库 `VERIFICATION.md` 文末「0.8.5 最终产物」。

### 0.8.5 最终产物（最终构建与解包核对后记录）

- 最终构建：`build.ps1` 退出码 **0**（脚本内 `cargo test --locked` **90 passed; 0 failed**，release wasm 构建成功）；解包到 `target/verify-0.8.5` 共 **21** 个条目，包内 `plugin.toml`、`settings.schema.json`、`dist/*`、全部 `icons/*.svg` 与仓库 SHA-256 逐项一致（mismatch=0）。
- `release/echo-hot-reload-0.8.5.oiplugin`：**318,953 B**，SHA-256 `d7e72bbff2313802b50015aa20c68ab671e414308eb87fc5fad1c646f67b0a1f`。
- `release/echo-agent-0.8.5.jar`：**15,767 B**，SHA-256 `dec2bf1065e06957c447914bd7c5cbdd5df9788337312d8f1fa9b81277f95ae8`（与 `dist/echo-agent.jar`、包内 `dist/echo-agent.jar` 一致）。
- `dist/plugin.wasm`：**643,250 B**，SHA-256 `f138d0bd47ae24f233ca8e8f4cb937012e448342d3cbc48c5967411b2c87d092`（与包内 `dist/plugin.wasm` 一致）。
- 真实 render HTML 哈希：`target/ui-check/panel-legacy-agent.html` 19,087 B `2e979a1bdc6fa872e58b65c47e1b8e6ace7f5e5f11ed9681a3d67c5f2dfb028e`；`panel-builtin-switched.html` 19,072 B `621bcd5e43e82a3479e45bc31579ade9a4997a072a51279ab93c291d4dfbe554`；`panel.html` 18,767 B `f02c1bdd91dd304bf9c361bb78930717c8939f328a2410b41a6620a07ca43658`；`panel-failed.html` 18,709 B `70466cb9fb13dbf889550a379d09f5e499e10bf3422651c1d08494ce22371f1f`。
- 宿主求值结果：`target/ui-check/manifest-mainmenu-0.8.5.json` 5,077 B `ef493248b8f8d5a5814505f77524801b0ad584c21aa2a1381b603a8a5f790321`；`toolbar-when-result-0.8.5.json` 452 B `2ba4871ec998e345897c28f7419f4bf352a30eac0b6c88757b192922d54faec6`（618 组、failed=0）；`toolbar-states-0.8.5.html` 15,319 B `29584cd88d8d748ad0f072652402b4d1d2c36c5610dab3f6288986b5744eed52`。
- 最终包内 jar 实测（`target/verify-0.8.5/dist/echo-agent.jar`，SHA-256 `dec2bf1065e06957c447914bd7c5cbdd5df9788337312d8f1fa9b81277f95ae8`）：`RELOAD_OK pid=39424 session=e182b6e7-ca58-4764-8cf8-5b2f70f8ed22 reload_count=1 VALUE=1->VALUE=2 same_process=true`；`LOCK_CONFLICT_OK status_unchanged=true`；`SPRING_REFRESH_OK REFRESH_CALL=1`、`STALE_OK host_session=''`、`WRONG_TARGET_OK state=refresh_failed`、`VALID_OK state=refreshed message=Spring refresh: 1 refreshed, 0 failed, 0 context(s) without refresh beans`、`OLD_SEQ_OK receipt unchanged`。
- 旧产物保留：与 `target/backup-before-0.8.5-20261218-114914/release-hashes-before.txt` 逐项对比，`echo-hot-reload-0.8.4.oiplugin`、`echo-agent-0.8.4.jar`、0.8.3/0.8.2/0.8.1/0.8.0/0.7.0 与旧 `echo-agent.jar` 全部未变，仅新增 0.8.5 两件。

## 0.8.5 修正：旧协议状态与提示文案收敛（2026-12-18）

- 改动文件：`src/redefined.rs`、`src/echo.rs`、`src/lib.rs`、`VERIFICATION.md`；不增加版本，未提交、未推送、未安装、未重启 OpenIDEA、未停止或干预真实服务运行。
- 旧协议不再报正常：`AgentPresence` 新增 `Legacy`（缺少 `request_target` / `request_seq` 的旧 refresh-only Agent）；顶部状态改为 `warn`：未切换显示短提示 `Agent 版本过旧`，切换后显示 `已选内置 Agent · 请重载插件并重启服务`。
- 提示与详情：`use_builtin` 返回短文案 `已选内置 Agent · 请重载插件并重启服务`；`restore_manual` 返回短文案 `已恢复原设置 · 请重载插件并重启服务`；切换后旧进程在 Spring 刷新行显示 `等待重启`；原手选路径移入 `<details class="refresh-detail">` 详情，不再出现在顶部提示。
- 新版生效与恢复入口：只有支持回执字段的新版 Agent 真正运行时，才清除 `等待重启` 与持久化的“请重载插件并重启服务”等待提示，状态恢复 `Agent 最近状态正常`；项目仍保留 `恢复原设置`（`data-action="restore-agent"`）入口。
- 测试：`cargo test --locked` → **91 passed; 0 failed**；新增 `waiting_restart_clears_when_new_agent_runs_and_restore_entry_stays`，扩展旧协议面板/内置偏好与状态测试，断言旧协议不报正常、短文案、路径仅在详情、新版生效无残留等待、恢复入口保留且不停止运行。
- 同一测试用新鲜 fixture 经真实 `Integration::render` 重新生成同名两份 HTML：`target/ui-check/panel-legacy-agent.html` **18,856 B**，SHA-256 `631eb60caeda587328e103f7743ecb0d2a051a8d383194829e755ca30f70ebea`；`target/ui-check/panel-builtin-switched.html` **18,982 B**，SHA-256 `60ff1377d0c09c8599c6de7464493ba0030fd4b74a0bc074f410fea006742711`。
- 构建与解包：`build.ps1` 退出码 **0**（脚本内 `cargo test --locked` 91 passed; 0 failed，release wasm 构建成功）；因旧 `dist/echo-agent.jar` 拒绝覆盖，将原 `dist` 移入 `target/backup-before-0.8.5-fix-20261218-115710/dist-locked`，从 `target/backup-before-0.8.5-20261218-114914/dist` 恢复后构建。解包到 `target/verify-0.8.5` 共 **21** 个文件，包内 `plugin.toml`、`settings.schema.json`、`dist/*`、`icons/*.svg` 与仓库 SHA-256 逐项一致（mismatch=0）。
- 最终产物（本修正轮，覆盖前节旧 0.8.5 哈希）：`release/echo-hot-reload-0.8.5.oiplugin` **320,018 B**，SHA-256 `afbb3d416436b95ec9594a5039d022d759459ca1c4728c6ca1a2685cb24bffd0`；`release/echo-agent-0.8.5.jar` **15,767 B**，SHA-256 `e2b2a86d1a770a601ed3f2924286bd8216a99ffbc511b68170f3b9c19e097bf9`（与 `dist/echo-agent.jar`、包内一致）；`dist/plugin.wasm` **644,479 B**，SHA-256 `8b83917294192b2c01489d5ee3745395ff9d05d456544cc51c3633402a3cef8b`（与包内一致）。其余历史 release 文件哈希与 `release-hashes-before.txt` 一致，仅重建 0.8.5 两件。
- 宿主条件组合：用解包后 `target/verify-0.8.5/plugin.toml` 提取 `target/ui-check/manifest-mainmenu-0.8.5.json`，运行 `verify-toolbar-when.mjs` 执行宿主 `context.ts` 原求值器：**618 组，failed: 0**，默认三按钮 `run-idle` / `compile-idle` / `auto-toggle-unknown`，`defaultAutoUnknownNotOff: true`；manifest SHA-256 `ef493248b8f8d5a5814505f77524801b0ad584c21aa2a1381b603a8a5f790321`，结果 `target/ui-check/toolbar-when-result-0.8.5.json` SHA-256 `2ba4871ec998e345897c28f7419f4bf352a30eac0b6c88757b192922d54faec6`。
- 最终包内 jar 真实 JVM 验收（`target/verify-0.8.5/dist/echo-agent.jar`，SHA-256 `e2b2a86d1a770a601ed3f2924286bd8216a99ffbc511b68170f3b9c19e097bf9`）：
  - 同进程方法体重载 + 双进程锁：`LOCK_CONFLICT_OK first_pid=52432 status_unchanged=true`；`RELOAD_OK pid=52432 session=619432aa-b295-44ac-b35d-6cadfab001c4 reload_count=1 VALUE=1->VALUE=2 same_process=true`。
  - refresh-only Spring 刷新：`STALE_OK session=e00d7d1d-82a3-4580-a294-85727f3f6a1a host_session=''`、`WRONG_TARGET_OK state=refresh_failed host_session=''`、`VALID_OK state=refreshed host_session='' message=Spring refresh: 1 refreshed, 0 failed, 0 context(s) without refresh beans`、`OLD_SEQ_OK receipt unchanged`、`SPRING_REFRESH_OK REFRESH_CALL=1`。

## 0.8.5 最终 UI 修正：重复通知与主按钮对比度（2026-12-18）

- 改动范围：仅 `src/lib.rs`、`target`（含备份、解包校验与 `target/ui-check`）、`dist`、`VERIFICATION.md`、`release` 中 0.8.5 两件；未改版本，未提交、未推送、未安装、未重启 OpenIDEA、未停止或干预宿主服务、未操作数据库。改动前备份：`target/backup-before-0.8.5-ui-20261218-120124`（含旧 `src/lib.rs`、旧 `dist`、旧 0.8.5 两件、旧 `ui-check` HTML 与 `release-hashes-before.txt`）。
- 重复通知：`ui_message_banner_except` 在渲染面板时跳过与状态卡标签完全相同的持久化通知；`panel-builtin-switched.html` 中 `已选内置 Agent · 请重载插件并重启服务` 只出现 1 次（状态卡），状态卡下方不再出现同文 `.notice`，`等待重启` 与 `恢复原设置` 按钮及折叠详情保留；恢复后的 `已恢复原设置 · 请重载插件并重启服务` 通知仍保留。
- 主按钮 CSS：改用 `.panel button.primary` 及 `:hover:not(:disabled)`、`:active:not(:disabled)`、`:disabled` 组合选择器提升优先级，正常/悬停/按下/禁用均保持 `background: var(--openidea-accent)`、`color: var(--openidea-fg-on-accent)`；禁用改为 `opacity:1` + `filter:brightness(.9)` 并保留 `disabled` 忙态与 `cursor:not-allowed`。
- 测试：`cargo test --locked` → **91 passed; 0 failed**；新增断言覆盖重复通知去除、恢复提示保留、主按钮四态 CSS 仍为实色强调底与对应前景色。
- 同名 HTML 已用真实 `Integration::render` 重新生成：`target/ui-check/panel.html` **19,234 B** SHA-256 `1a0ba416e8fb0f50d7e5bb7ddca591a8bf252adfd8fb75a2b4e591b7e405ddf9`；`target/ui-check/panel-builtin-switched.html` **19,344 B** SHA-256 `25ca7ffd3c5fdef9918876acab60132c1b51bcd5601781769673a8edb0a4dbb2`。
- 构建与解包：`build.ps1` 退出码 **0**（脚本内 `cargo test --locked` 91 passed; 0 failed，release wasm 构建成功）；因旧 `dist/echo-agent.jar` 拒绝覆盖，已将原 `dist` 移入 `target/backup-before-0.8.5-ui-20261218-120124/dist-original-locked`，从备份 `dist` 恢复后构建。解包到 `target/verify-0.8.5` 共 **21** 个文件，包内 `plugin.toml`、`settings.schema.json`、`dist/*`、`icons/*.svg` 与仓库 SHA-256 逐项一致（mismatch=0）。
- 最终产物（本修正轮，覆盖前节旧 0.8.5 哈希）：`release/echo-hot-reload-0.8.5.oiplugin` **316,914 B** SHA-256 `acb3e4c4ebf73dec846c06215164a10f7145d8471996f4814c46f05f86ef2860`；`release/echo-agent-0.8.5.jar` **15,767 B** SHA-256 `d99ed91841a17154baec0f73d3557c8ac2bd2a9bc9d40c32b90873b3f1b01fb4`（与 `dist/echo-agent.jar`、包内一致）；`dist/plugin.wasm` **645,037 B** SHA-256 `18416f10bc909a22e60709b05557b83d398be03b3135ff8ca6c16b9dab9fb71c`（与包内一致）。
- 旧包保留核对：与 `target/backup-before-0.8.5-ui-20261218-120124/release-hashes-before.txt` 逐项对比，仅 `release/echo-hot-reload-0.8.5.oiplugin`、`release/echo-agent-0.8.5.jar` 两件变化；其余 0.8.4/0.8.3/0.8.2/0.8.1/0.8.0/0.7.0 与旧 `echo-agent.jar` 哈希未变。
- 最终包内 jar 类核对：`target/verify-0.8.5/dist/echo-agent.jar` 与前次 0.8.5 jar 解包逐文件 SHA-256 对比，7 个条目（6 个 `.class` + `META-INF/MANIFEST.MF`）全部相同（`classSame=True`）。
- 宿主条件组合：用解包后 `target/verify-0.8.5/plugin.toml` 提取 `target/ui-check/manifest-mainmenu-0.8.5.json`，运行 `verify-toolbar-when.mjs` 执行宿主 `context.ts` 原求值器：**618 组，failed: 0**，`defaultButtons=["run-idle","compile-idle","auto-toggle-unknown"]`、`defaultAutoUnknownNotOff: true`；manifest SHA-256 `ef493248b8f8d5a5814505f77524801b0ad584c21aa2a1381b603a8a5f790321`，结果 SHA-256 `2ba4871ec998e345897c28f7419f4bf352a30eac0b6c88757b192922d54faec6`。
- 未验证：本机沙箱内 `ego-browser` 无法连接 bootstrap，未能在本轮重新启动 Chromium 实测；CSS 优先级与禁用态已由单测断言覆盖，离线 HTML 已更新供外部浏览器复核。

## 0.8.6 预览版：多项目隔离、窗口归属与并行运行（2026-12-18）

- 改动前备份：`target/backup-before-0.8.6-20261218-135554`（含改动前 `src`、`docs`、`dist`、`release`、`icons`、`agent`、`vendor`、`build.ps1`、`Cargo.toml/lock`、`plugin.toml`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`release-hashes-before.txt`、`git-status.txt`、`git-diff.txt`；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库）。构建前旧 `dist/echo-agent.jar` 因 Windows 权限无法覆盖，将原 `dist` 移入备份目录 `dist-original-locked`，从备份 `dist` 恢复后构建成功。
- 根归属与项目键（`src/lib.rs`、`src/auto.rs`、`src/echo.rs`、`src/fast.rs`、`src/redefined.rs`）：新增 `canonical_root` 统一斜杠、`\\?\`/`\\?\UNC\` 前缀、重复分隔符、`.` 段与 Windows 盘符/UNC 大小写；所有项目键按完整规范化根隔离（普通长度保留完整根，超长根用 128 位 FNV-1a 双哈希，键总长不超宿主 256 字节上限）。同名目录 `/work/one/demo` 与 `/work/two/demo` 键不同；`D:\Work\Demo`/`d:/work/demo`/`\\?\D:\work\demo\` 键一致；旧版键可读并迁移，`try_lock` 仍是每项目 `.echo-agent/agent.lock`。
- 运行/编译事件归属（`src/auto.rs`）：RunStarted/RunExited 先按各项目待启动占位与跟踪 id 匹配，窗口上下文只作当前窗口项目优先；迟到或错误窗口上下文事件按实际占位/id 归属，归不到则不猜测；A 退出不影响 B，即使两项目持有相同运行 id；文件事件按路径最长项目前缀归属；定时器按项目 id 路由，窗口已切换时不在错误窗口执行 `debug.reloadChangedClasses`，改用项目定向通知；`project-closed` 订阅并清理该项目瞬态请求/忙碌 id，保留开关、耗时与编译历史。
- 窗口上下文与全局中性（`src/auto.rs`、`src/lib.rs`、`plugin.toml`）：`set_context` 与 `set_window_status_item` 只在有窗口归属的渲染/命令/事件路径发布；插件激活、全局定时器与项目关闭不再读取 `auto-active-root` 广播状态，改为清理旧指针并把全局状态项/三个全局 context 键保持中性（状态栏静态文案也改为 `Echo Hot Reload`）。未配置项目渲染时移除当前窗口覆盖，退回中性全局。
- 过期持久化状态与界面短提示（`src/auto.rs`、`src/lib.rs`）：瞬态运行/编译/打包 id 记录插件实例确认标记；旧存储缺少标记或来自旧实例时，状态栏显示「上次状态未确认 · 自动开/关」，面板显示「上次状态未确认 / 点『重新同步』确认本地状态（不会停止进程）」，运行请求被拦时提示先重新同步；新宿主 RunStarted/RunExited 可接管旧状态并保留历史编译耗时，仍不自动解锁、不调用 `stop_run`。保留快速双击防重、手动重新同步、`debug` 手动刷新与旧 refresh-only 协议拒绝保护。
- Rust 回归测试：`cargo test --locked` → **94 passed; 0 failed**。新增 `canonical_roots_and_keys_prevent_collisions_and_restore_legacy_variants`、`two_projects_interleaved_events_stay_isolated_and_wrong_attribution_never_poisons_other_project`（覆盖同名目录、不同开关、相同运行 ID、A 退出不影响 B、错误窗口归属、定时器归属、旧状态恢复、全局中性、项目关闭）、`activation_keeps_global_neutral_and_does_not_broadcast_last_project`、`render_two_independent_projects_to_target_ui_check_without_cross_state`；更新重载恢复与版本断言。
- 真实 render HTML（同一测试生成）：`target/ui-check/panel-project-a-0.8.6.html`（A 运行中 + 编译完成 2.3s）与 `target/ui-check/panel-project-b-0.8.6.html`（B 已暂停 + 编译失败），以及原有 `panel.html`、`panel-failed.html`、`panel-legacy-agent.html`、`panel-builtin-switched.html` 均由真实 `Integration::render` 输出。
- 工具栏条件组合：用解包后 `target/verify-0.8.6/plugin.toml` 提取 `target/ui-check/manifest-mainmenu-0.8.6.json`，运行 `verify-toolbar-when.mjs` 执行宿主 `context.ts` 原求值器：**618 组，failed: 0**，`defaultButtons=["run-idle","compile-idle","auto-toggle-unknown"]`、`defaultAutoUnknownNotOff: true`、`hiddenVariants: true`；结果 `target/ui-check/toolbar-when-result-0.8.6.json`。
- 最终包内 jar 双项目真 JVM 验收（脚本 `target/acceptance-two-jvm/run.ps1`，临时项目 `target/acceptance-two-jvm/work/{alpha,beta}/demo`，同名目录；jar 指向 `target/verify-0.8.6/dist/echo-agent.jar`，SHA-256 `0f72ff960c7d80d711da4e418a98520a13932aabaf976a0cd5818644ab964517`）：两个 JVM 同时运行且 PID/会话不同（PID 15376/37100）；仅重编 A 方法体时 `A_VALUE=1->2`、`B_VALUE=1`、`B_reload_count=0`；仅重编 B 时 `B_VALUE=1->7`、`A_VALUE=2`、`A_reload_count=1`；停止 A 后 B 仍同进程会话重载 `VALUE=7->9`、`reload_count=2`；同项目第二 JVM 仍报 `LOCK_CONFLICT` 且 A 的 `status.json` 未变；仅清理脚本自身启动的两个 Java 进程（`A_EXITED=True B_EXITED=True`，PID 15376/37100）。
- 未验证限制：未在真实 OpenIDEA `^1.23` 会话安装 0.8.6 做 GUI 多窗口实拍；宿主无查询活跃 run 列表的 SDK，插件重载后旧持久化运行 id 仍以「上次状态未确认」提示并由用户手动重新同步或新事件接管，不猜测性解锁；`java-classes-redefined` 事件负载不含项目根，窗口已切换时仍按当前窗口项目记录（debug 手动刷新保护未放宽）。

### 0.8.6 最终产物（最终构建与解包核对后记录）

- 最终构建：`build.ps1` 退出码 **0**（脚本内 `cargo test --locked` **94 passed; 0 failed**，release wasm 构建成功）；解包到 `target/verify-0.8.6` 共 **21** 个文件，包内 `plugin.toml`（version 0.8.6，activation 含 `on-event:project-closed`）、`settings.schema.json`、`dist/*`、全部 `icons/*.svg`、`docs/*`、`README.md`、`CHANGELOG.md`、`THIRD_PARTY_NOTICES.md` 与仓库 SHA-256 逐项一致（resource_mismatch=0；仓库 `VERIFICATION.md` 在本记录后追加最终哈希说明，包内为构建时版本）。
- `release/echo-hot-reload-0.8.6.oiplugin`：**333,936 B**，SHA-256 `6c315242d99eb0993191e854e26d2045a278c103fe0a043967e4acc27075f50d`。
- `release/echo-agent-0.8.6.jar`：**15,767 B**，SHA-256 `0f72ff960c7d80d711da4e418a98520a13932aabaf976a0cd5818644ab964517`（与 `dist/echo-agent.jar`、包内 `dist/echo-agent.jar` 一致）。
- `dist/plugin.wasm`：**668,883 B**，SHA-256 `b591c6321c66cbb3f5fa1e67b191fdec435619cd05ff693eb46d63cc1a0dfcd8`（与包内 `dist/plugin.wasm` 一致）。
- 真实 render HTML：`target/ui-check/panel-project-a-0.8.6.html` **19,179 B** SHA-256 `a65125b20305cce3c78eb28d329f35ebc4e07dfba94d21574219bd48a1d6fa96`；`target/ui-check/panel-project-b-0.8.6.html` **19,002 B** SHA-256 `6e465531325c005453d9dbd1fcd4db6cee06045b5ff7ea6a1536b1a044884482`；`panel.html` **19,234 B** `1a0ba416e8fb0f50d7e5bb7ddca591a8bf252adfd8fb75a2b4e591b7e405ddf9`；`panel-failed.html` **19,176 B** `7f5939c92c3315edf974371ad3bd80032c3fbd12b7d47805b6e825d0bc7ab8d2`；`panel-legacy-agent.html` **19,323 B** `21e46e58eccc909301cccdf551db9f9a80689062e223d952487ab5f4978db4a1`；`panel-builtin-switched.html` **19,344 B** `25ca7ffd3c5fdef9918876acab60132c1b51bcd5601781769673a8edb0a4dbb2`。
- 宿主求值结果：`target/ui-check/manifest-mainmenu-0.8.6.json` **5,109 B** SHA-256 `193e976edc6d41458806edeae783c1977295a3504c0e8134bc55ce4f46d65103`；`target/ui-check/toolbar-when-result-0.8.6.json` **452 B** SHA-256 `843e7bbc1af0a8bc07ee07bb17b6cb4ac32f2380893135c0c910569d7a91e048`（618 组，failed=0）。
- 旧产物保留：与 `target/backup-before-0.8.6-20261218-135554/release-hashes-before.txt` 逐项对比，历史 0.8.5/0.8.4/0.8.3/0.8.2/0.8.1/0.8.0/0.7.0 与旧 `echo-agent.jar` 全部哈希未变，仅新增 0.8.6 两件。

## 0.8.6 最终纠偏：窗口失败早退与全局中性（2026-12-18）

- 改动前备份：`target/backup-before-0.8.6-final-fix-20261218-140118`（含改动前 `src`、`dist`、`target/ui-check`、`VERIFICATION.md`、旧 0.8.6 两件及 `release-hashes-before.txt`；旧 `dist` 因 Windows 文件占用另移入该备份 `dist-original-locked` 后从备份恢复构建，未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库）。本轮未修改宿主 `target/openidea-src` 与 `vendor/`。
- 修复（`src/auto.rs` 第 516-545、568-570 行附近）：`status_window` 拆出可测试的 `status_window_with`，先校验当前调用窗口项目与目标 `root` 一致（`host::invoking_project()` + `same_root`）；无窗口、跨项目窗口或 `host::set_window_status_item` 失败时记录 Warn 并立即返回，不再继续调用 `publish_context_window`。`publish_context_window` 自身再次校验 `current_window_matches(root)`，避免任何直接发布落到无 client 的全局上下文；激活/项目关闭仍只走 `reset_global_neutral` 的显式中性清理。复核 `src/*.rs`：`set_context`/`remove_context`/状态项发布入口只有 `auto.rs` 这几处，定时器仍按项目 id 与窗口归属双重限制。
- 失败路径测试（`src/auto.rs` 第 1817 行 `window_status_failure_or_wrong_window_never_publishes_global_context`）：覆盖窗口状态项写入失败不发布任何 context/状态项、无窗口保持中性、当前窗口属于其他项目时不污染 B 的 context/状态栏，以及窗口与项目一致时正常发布 `running`/`failed`/`auto=true`；同时保留 `src/auto.rs` 原有双项目定时器/事件隔离测试。为 `status_bar_shows_compact_auto_switch_compile_result_and_details_in_tooltip` 补 `project.read` 能力（校验当前窗口项目所需）。
- 自动化：`cargo test --locked` → **95 passed; 0 failed**；`build.ps1` 退出码 **0**（脚本内 `cargo test --locked` 95 passed、release wasm 构建成功），解包到 `target/verify-0.8.6` 共 **21** 个文件，包内资源与仓库 SHA-256 逐项一致（`RESOURCE_MISMATCH=0`）。
- 618 条件组合：用解包后 `target/verify-0.8.6/plugin.toml` 重新提取 `target/ui-check/manifest-mainmenu-0.8.6.json`，执行 `node target/ui-check/verify-toolbar-when.mjs ...` 调用宿主 `context.ts` 原求值器：**618 组，failed: 0**，`defaultButtons=["run-idle","compile-idle","auto-toggle-unknown"]`、`defaultAutoUnknownNotOff: true`、`hiddenVariants: true`。
- 最终包双 JVM 验收（`target/acceptance-two-jvm/run.ps1`，jar 指向 `target/verify-0.8.6/dist/echo-agent.jar`，SHA-256 `3f297be0f47c254137caf2911a303cde7312c3ae45e2f2d167d7c8a5a8f78845`）：`BOTH_READY pidA=35864 pidB=21488 sessionA=1e6fe0b9-9846-4ed1-866d-9185bd672910 sessionB=0dbd7cfa-3731-4eb3-ade3-086557056fc4`；`LOCK_CONFLICT_OK projectA_status_unchanged=true`；仅改 A 时 `A_ONLY_RELOAD_OK A_VALUE=1->2 B_VALUE=1 B_reload_count=0`；仅改 B 时 `B_ONLY_RELOAD_OK B_VALUE=1->7 A_VALUE=2 A_reload_count=1`；停止 A 后 B 同进程重载 `STOP_A_B_STILL_RELOAD_OK reload_count=2 VALUE=7->9 same_process=true`；脚本仅清理自身启动的两个 Java 进程（`A_EXITED=True B_EXITED=True`）。
- 真实 render HTML 保留（均由测试重新生成，字节哈希不变）：`target/ui-check/panel-project-a-0.8.6.html` **19,179 B** SHA-256 `a65125b20305cce3c78eb28d329f35ebc4e07dfba94d21574219bd48a1d6fa96`；`panel-project-b-0.8.6.html` **19,002 B** `6e465531325c005453d9dbd1fcd4db6cee06045b5ff7ea6a1536b1a044884482`；`panel.html` **19,234 B** `1a0ba416e8fb0f50d7e5bb7ddca591a8bf252adfd8fb75a2b4e591b7e405ddf9`；`panel-failed.html` **19,176 B** `7f5939c92c3315edf974371ad3bd80032c3fbd12b7d47805b6e825d0bc7ab8d2`；`panel-legacy-agent.html` **19,323 B** `21e46e58eccc909301cccdf551db9f9a80689062e223d952487ab5f4978db4a1`；`panel-builtin-switched.html` **19,344 B** `25ca7ffd3c5fdef9918876acab60132c1b51bcd5601781769673a8edb0a4dbb2`。
- 最终产物（覆盖前节 0.8.6 旧哈希）：`release/echo-hot-reload-0.8.6.oiplugin` **334,771 B** SHA-256 `36081ca837dc68c3f2e81b14b369a91dfae45cabf3ea7c417a96b4d221ae91d0`；`release/echo-agent-0.8.6.jar` **15,767 B** SHA-256 `3f297be0f47c254137caf2911a303cde7312c3ae45e2f2d167d7c8a5a8f78845`（与 `dist/echo-agent.jar`、包内一致）；`dist/plugin.wasm` **669,253 B** SHA-256 `2e6b8b64e11fccd56cd664185b2f0ad031a75c27599ca3c55130a250efe3201c`（与包内一致）。宿主求值结果：`target/ui-check/manifest-mainmenu-0.8.6.json` **5,109 B** `193e976edc6d41458806edeae783c1977295a3504c0e8134bc55ce4f46d65103`；`target/ui-check/toolbar-when-result-0.8.6.json` **452 B** `843e7bbc1af0a8bc07ee07bb17b6cb4ac32f2380893135c0c910569d7a91e048`。旧 release 产物与 `target/backup-before-0.8.6-final-fix-20261218-140118/release-hashes-before.txt` 逐项对比仅 0.8.6 两件变化，历史版本全部未变。

## 0.8.7 预览版：热重载失败恢复与稳定性（2026-12-18）

- 改动前备份：`target/backup-before-0.8.7-20261218-140841`（含改动前 `src`、`agent`、`docs`、`dist`、`release`、`icons`、`vendor/openidea-plugin`、`build.ps1`、`Cargo.toml/lock`、`plugin.toml`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md` 与 `release-hashes-before.txt`；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库）。本机沙箱下 `git status/diff` 直接管道捕获失败（`\\.\pipe\LOCAL\... Access is denied`），备份保留了文件与旧包哈希清单；构建时因旧 `dist/echo-agent.jar` 拒绝覆盖，将原 `dist` 移入备份 `dist-original-locked` 后从备份 `dist` 恢复再构建。
- 修复确认缺陷（0.8.6 实测证据）：
  - 同批/连续失败后的过期状态：0.8.6 `EchoAgent` 每个类单独 `report`，同批好类成功会被随后坏类失败覆盖，或坏类失败后无关好类成功会把顶层 `state` 写成 `reloaded` 但保留 `pending_failures=1`/`pending_restart=true`（`target/probe-batch.ps1` 用旧 `dist/echo-agent.jar` 实测 `PARTIAL status` 即如此）；插件 `AgentPresence` 只看 `state`，面板误显示「Agent 最近状态正常」、重载记录误显示「类重载成功」。修复：Agent 按扫描批次聚合结果（`agent/src/main/java/dev/echo/agent/EchoAgent.java` 第 157-341 行），有成功且有未解决失败/需重启/未加载时写 `partial_reload`，绝不写 `reloaded`；`reloaded` 表示全部待处理失败清零（恢复兼容方法体后重新回到 `reloaded`）。结构变更消息统一带 `Restart required:`，保留旧方法体且可继续恢复热更新；单结果日志与状态行去重，不再重复打印同一失败。
  - 面板区分与旧状态兼容：`src/redefined.rs` 第 89、222-231、238-265 行解析 `pending_failures`/`pending_restart`，新增 `AgentPresence::{Reloaded, Partial, RestartRequired}`；旧版 Agent 即使写 `reloaded` 但带未解决失败也按 `Partial` 处理。`src/lib.rs` 第 1501-1517 行分别渲染「全部成功：类已热更新」「部分成功：部分类已热更新，其余需修复或重启」「需要重启服务：结构变更不支持热更新」「Agent 最近操作失败」。`src/echo.rs` 第 123-146 行重载记录同步显示部分成功、需重启与逐类未应用原因。旧 refresh-only 协议拒绝发送、debug 仅手动刷新/不自动写请求的规则未改。
  - 状态写入稳定性：在 100 次更新实测中复现一次 `status.json.tmp -> status.json` 的 `AccessDeniedException`（外部读取者短暂打开 `status.json` 时单次原子替换失败，旧实现直接丢弃更新，导致输出已是 `VALUE=40` 而 `status.json` 停在 `reload_count=38` 的过期状态）。修复：`EchoAgent.writeStatus`（`agent/src/main/java/dev/echo/agent/EchoAgent.java` 第 341-365 行）重试写入与替换最多 20 次（间隔 25ms），仍失败才写出明确错误。
  - Spring 刷新失败反馈：真实 Bean 抛异常已实测 `refresh_failed` 回执保留目标 UUID/seq 与 `boom-refresh` 原因（`target/probe-spring-fail.ps1`）；插件刷新反馈已能显示 `[错误] Spring 刷新失败…`（`src/redefined.rs` 测试补充 `refresh_note` 断言），本轮未改 `SpringRefresher` 生产逻辑，新增真实失败夹具与回归断言锁定该行为。
- 仓内可重跑回归脚本：`tests/run-regression.ps1`（UTF-8 BOM，兼容 Windows PowerShell 5.1）与 `tests/fixtures/spring/`。覆盖：① 预编译 100 个不同方法体，同一 JVM 逐次替换并等待实际 `VALUE` 输出，记录每次耗时与失败数；中途注入结构变更（新增字段）校验需重启且旧值不变，再恢复兼容方法体校验恢复成功并清零待重启；② 同批好类方法体 + 坏类结构变更 → `partial_reload`/部分成功，继续改好类仍不冒充全部成功，修复坏类后回到 `reloaded` 全部成功；③ 同名目录双项目独立 JVM 隔离、锁冲突、A 退出不影响 B；④ 离线本地 m2 依赖的真实 Spring `ContextRefresher` 成功回执（残留请求忽略、错误目标拒绝、旧 seq 忽略、`host_session=''`）与刷新失败回执；⑤ 若本机宿主 `context.ts` 证据存在则复跑工具栏 618 组条件组合。
- 自动化：`cargo test --locked --offline` → **96 passed; 0 failed**；Java 桩 `EchoAgentReliabilityTest` → `2 scenarios passed`；`tests/run-regression.ps1 -Jar target/probe-agent.jar -Updates 5 -SkipToolbar` 快速试跑全部通过（5 次更新失败 0，双项目与 Spring 成功/失败均通过）。最终 100 次更新、解包校验与最终产物哈希在构建后追加。
- 环境条件核查（只读，未启动宿主、未安装插件）：
  - 离线 Spring 依赖：`%USERPROFILE%\.m2\repository\org\springframework\boot` 存在 `spring-boot` **2.7.18 / 3.2.11**、`spring-boot-starter-web` 同版本、`spring-boot-starter-parent` 2.3.2.RELEASE/2.7.10/2.7.17/2.7.18/2.7.7/3.3.0 及 110 个 Boot jar；Spring 刷新回归实际使用本地 `spring-context 5.3.39` + `spring-cloud-context 3.1.8` 离线 classpath。未启动完整 Spring Boot 服务。
  - 本机 OpenIDEA 0.1.61（`D:\dev\OpenIDEA\openidea.exe`）隔离 profile 条件已确认：宿主源码 `target/openidea-src/crates/ide-host/src/data_dirs.rs` 第 8-20、43-74、107-115 行定义 `OPENIDEA_CONFIG_DIR`、`OPENIDEA_DATA_DIR`、`OPENIDEA_LOCAL_DATA_DIR`、`OPENIDEA_LOG_DIR`（须绝对路径，实际目录追加标识符 `ai.l0ng.openidea`），并支持可执行文件同目录 `openidea.properties`（`KEY=value`，环境变量优先、相对值相对该文件目录）；安装的 0.1.61 二进制中确认存在 `OPENIDEA_DATA_DIR`/`OPENIDEA_CONFIG_DIR`/`OPENIDEA_LOCAL_DATA_DIR` 字符串。安装目录未发现 `openidea.properties`。下一轮可用四个绝对隔离目录环境变量 + 独立测试项目目录启动隔离宿主（本轮未启动、未写入用户 `%APPDATA%`/`%LOCALAPPDATA%`）。
- 未验证限制：未在真实 OpenIDEA 0.1.61 会话中安装 0.8.7 或做 GUI 实拍/断点调试联调；未启动完整 Spring Boot 应用；工具栏 618 检查沿用本机 `target/openidea-evidence/src__platform__context.ts` 原求值器离线执行。

### 0.8.7 最终构建、100 次真实 JVM 回归与产物

- 最终构建：`powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\build.ps1` 退出码 **0**（脚本内 `cargo test --locked` **96 passed; 0 failed**，release wasm 构建成功）；解包到 `target/verify-0.8.7` 共 **21** 个条目，包内 `plugin.toml`（version 0.8.7）、`settings.schema.json`、`dist/plugin.wasm`、`dist/echo-agent.jar`、`dist/OPENIDEA-SDK-LICENSE`、`README.md`、`CHANGELOG.md`、`docs/design.md` 与仓库 SHA-256 逐项一致（`MISMATCH=0`，包内 `VERIFICATION.md` 为追加最终哈希前的构建时版本）。
- 最终产物：
  - `release/echo-hot-reload-0.8.7.oiplugin`：**340,366 B**，SHA-256 `b5870f96805ea5a13aa512d36f165ecaadc8850f79f6593e01fd41ce282f4a8c`。
  - `release/echo-agent-0.8.7.jar`：**17,556 B**，SHA-256 `350cdd257657d533de571233382a0786b747d5036475bdb6eeb365af98367be2`（与 `dist/echo-agent.jar`、解包后 `target/verify-0.8.7/dist/echo-agent.jar` 一致）。
  - `dist/plugin.wasm`：**673,681 B**，SHA-256 `174fb8593e658db53c5a2942f723a02125b5462d83455f71869e5943eed6bcf4`（与包内一致）。
  - 旧产物保留：与 `target/backup-before-0.8.7-20261218-140841/release-hashes-before.txt` 逐项对比，历史 0.8.6/0.8.5/0.8.4/0.8.3/0.8.2/0.8.1/0.8.0/0.7.0 与旧 `echo-agent.jar` 全部哈希未变（`OLD_CHANGED=0`），仅新增 0.8.7 两件。
- 最终包内 Agent 真实 JVM 回归（`powershell.exe -NoProfile -ExecutionPolicy Bypass -File tests\run-regression.ps1 -Jar target\verify-0.8.7\dist\echo-agent.jar -Updates 100`，`jar_sha256=350cdd257657d533de571233382a0786b747d5036475bdb6eeb365af98367be2`）：
  - 同进程 100 次不同方法体更新（预编译 100 个 `Demo.class` 后逐次替换并等待应用实际输出 `VALUE`）：`METHOD_UPDATES_OK updates=100 failures=0 min_ms=806.4 avg_ms=1,077.9 p95_ms=1,060.7 max_ms=4,663.0`（单次耗时含 15ms 轮询与 Agent 两次 500ms 扫描防抖）。
  - 中途结构变更与恢复：`STRUCTURAL_FAILURE_OK state=restart_required pending_restart=true message_requires_restart=true old_value_kept=50`；恢复兼容方法体后 `RECOVERY_OK value=51 state=reloaded pending_failures=0 pending_restart=false reload_count=50`，最终 `reload_count=100`、PID/会话不变。
  - 同批好坏类：`SAME_BATCH_PARTIAL_OK state=partial_reload class=Bad,Good pending_failures=1 pending_restart=True VALUE=11->21`；Bad 未修复时继续更新 Good 仍为 `PARTIAL_STATE_NOT_STALE_OK state=partial_reload reload_count=2 pending_failures=1 VALUE=21->31`；修复 Bad 后 `BATCH_FULL_RECOVERY_OK state=reloaded reload_count=3 pending_failures=0 pending_restart=False VALUE=31->32`。
  - 双项目隔离：`TWO_PROJECT_READY_OK pidA=49752 pidB=56404`、`TWO_PROJECT_LOCK_CONFLICT_OK status_unchanged=true`、`TWO_PROJECT_A_ONLY_OK A_VALUE=1->2 B_VALUE=1 B_reload_count=0`、`TWO_PROJECT_B_ONLY_OK B_VALUE=1->7 A_VALUE=2 A_reload_count=1`、`TWO_PROJECT_STOP_A_B_OK pidB=56404 reload_count=2 VALUE=7->9 same_process=true`。
  - 离线 Spring：`SPRING_STALE_OK`、`SPRING_WRONG_TARGET_OK state=refresh_failed host_session=''`、`SPRING_REFRESH_OK state=refreshed host_session='' message=Spring refresh: 1 refreshed, 0 failed, 0 context(s) without refresh beans`、`SPRING_OLD_SEQ_OK receipt_unchanged=true`、`SPRING_FAILURE_FEEDBACK_OK state=refresh_failed request_seq=5 message=... IllegalStateException: boom-refresh`。
  - 工具栏条件组合：使用 `target/ui-check/extract-toolbar-manifest.py` 从 0.8.7 `plugin.toml` 提取 manifest，再用宿主 `context.ts` 原求值器运行 `verify-toolbar-when.mjs`：**618 组，`failed: 0`**，`defaultButtons=["run-idle","compile-idle","auto-toggle-unknown"]`、`defaultAutoUnknownNotOff: true`、`hiddenVariants: true`（结果 `target/regression-0.8.7/toolbar-when-result-0.8.7.json`）。
- 下一步真实调试可用条件：本机已确认可用 OpenIDEA 0.1.61 与隔离目录环境变量（`OPENIDEA_CONFIG_DIR` / `OPENIDEA_DATA_DIR` / `OPENIDEA_LOCAL_DATA_DIR` / `OPENIDEA_LOG_DIR` 指向工作区外或 `target` 下的独立绝对目录）；离线 Maven 仓库具备 Spring Boot 2.7.18/3.2.11 与 Spring Cloud 刷新依赖；真实 GUI 安装、调试器类重定义与完整 Spring Boot 服务启动仍需在隔离 profile 中由主人授权后进行，本轮未启动宿主、未安装到用户 IDE、未操作数据库或真实业务服务。

## 真实 Spring Boot 调试与 OpenIDEA 隔离验收（2026-12-18）

- 允许范围内新增文件：`tests/debug-spring-jdi.ps1`、`tests/fixtures/debug/DebugTarget.java.template`、`tests/fixtures/debug/echodebug/EchoDebugApp.java`、`tests/fixtures/debug/echodebug/JdiDriver.java`；临时产物在 `target/debug-spring-jdi-0.8.7`、`target/openidea-test-0.1.61`；追加 `VERIFICATION.md` 前已备份到 `target/backup-before-debug-verification-20261218-143755/VERIFICATION.md`。未改业务源码、宿主源码、用户配置、插件或 release 产物，未提交、未推送、未操作数据库。
- 最终包内 Agent：`target/verify-0.8.7/dist/echo-agent.jar`，SHA-256 `350cdd257657d533de571233382a0786b747d5036475bdb6eeb365af98367be2`。
- 真实 Spring Boot + JDI 回归（`pwsh -NoProfile -ExecutionPolicy Bypass -File .\tests\debug-spring-jdi.ps1`，本地 JDK `17.0.12`，离线 Boot `2.7.18` + Spring `5.3.31` + Spring Cloud `3.1.8`）实际结果：
  - 独立最小 `@SpringBootApplication`（非 Web）启动，`SPRING_READY beans=71 refresher=true refreshScope=true`。
  - 子 JVM 仅绑定回环：`JDWP_LISTENING address=127.0.0.1:10605 pid=17624`；JDI 命中 `echodebug.DebugTarget.value` 第 5 行并读到局部变量 `HIT1 value=1`。
  - 通过 `VirtualMachine.redefineClasses` 替换方法体为返回值 2 的字节码：`REDEFINE_OK class=echodebug.DebugTarget bytes=364`；应用实际输出 `VALUE=2`（`APP_VALUE_AFTER_REDEFINE=true`）。
  - 断点是否重设：`OLD_BREAKPOINT_HIT_AFTER_REDEFINE=false`，即类重定义后原 JDI `BreakpointRequest` 不再命中；重新设置断点后 `RESET_BREAKPOINT_HIT=true value=2 line=5`，确证必须重设断点才能再次命中。
  - 手动发送目标匹配的 refresh-only 请求（`seq=10`、`target=<Agent session>`）后 Agent 回执 `SPRING_REFRESH_OK state=refreshed message=Spring refresh: 1 refreshed, 0 failed, 0 context(s) without refresh beans env_events=1 host_session=''`，且 `PID_SESSION_UNCHANGED=true pid=17624`；子 JVM 输出真实 `ENV_CHANGE_EVENT=1`。脚本清理自身启动的子 JVM 与 JDI 驱动：`DRIVER_EXITED=True exit=`（Windows 下 `Start-Process` 未返回 ExitCode）、`APP_EXITED=True pid=17624`，最终 `DEBUG_JDI_SPRING_PASS`。证据日志在 `target/debug-spring-jdi-0.8.7/run/{app.out.log,driver.out.log,status.json}`。
- OpenIDEA 0.1.61 只读核查：
  - 安装版本 `D:\dev\OpenIDEA\openidea.exe` FileVersion/ProductVersion `0.1.61`；宿主 `target/openidea-src/crates/ide-host/src/data_dirs.rs` 第 8-20、43-74、107-115 行定义 `OPENIDEA_CONFIG_DIR`、`OPENIDEA_DATA_DIR`、`OPENIDEA_LOCAL_DATA_DIR`、`OPENIDEA_LOG_DIR`，值须为绝对路径，实际目录追加 `ai.l0ng.openidea`；可执行文件同目录 `openidea.properties` 可设置同四键，环境变量优先、相对值相对 properties 所在目录。二进制字符串确认四个变量、`openidea.properties`、`0.1.61`、`ai.l0ng.openidea`。
  - 单实例/转发：二进制含 `tauri-plugin-single-instance-2.5.5/src/platform_impl/windows.rs` 及字符串 `single_instance failed to forward arguments to the running instance within ? ms`、`single_instance detected an existing instance mutex, but the target window was not found within 1000ms`、`Cannot identify the single-instance receiver`；启动日志显示外部命令监听管道 `\\.\pipe\openidea-<hash>`。宿主 `target/openidea-src/AGENTS.md` 第 184 行说明调试构建按 worktree 路径区分身份、安装发布版使用正常 release 身份且可与调试 worktree 共存；四个目录变量只改变数据目录，未见按目录变量分离 release 单实例标识，故 release 实例与用户现有 release IDE 共用单实例锁/转发，**只能在主人确认没有运行中的 OpenIDEA 时启动隔离实例**。
  - 插件安装路径（源码 `crates/ide-host/src/plugins/{mod.rs,install.rs}` 与 `crates/ide-host/src/bin/openidea-plugin/main.rs`）：`<plugins_dir>/<id>/<version>/` 加 `active`/`previous` 指针文件，安装包哈希记录在 `.package-hash`，授权账本为 `<plugins_dir>/grants.json`；项目插件在 `<root>/.openidea/plugins/`，链接插件记录 `links.json`；CLI 帮助声明 `OPENIDEA_PLUGINS_DIR`（默认应用数据目录）。用户现有 `%APPDATA%\ai.l0ng.openidea\plugins\local.jrebel-integration\active` 仍为 `0.8.5`，未改动。
- 隔离实例启动尝试（启动前 `Get-Process openidea` 数量为 0；未启动用户默认配置）：
  - 在 `target/openidea-test-0.1.61` 建立独立四目录与双项目夹具 `work/alpha/demo`、`work/beta/demo`，并把 `release/echo-hot-reload-0.8.7.oiplugin` 解包布置到隔离数据目录 `data/ai.l0ng.openidea/plugins/local.jrebel-integration/0.8.7`（`active=0.8.7`，包内文件 21 个、wasm/jar 哈希与最终产物一致）；未复制用户 `grants.json`，首次加载仍需在隔离实例中由用户同意权限。
  - `openidea.exe --cli --help` 在隔离环境下正常输出 CLI 帮助（仅帮助，未启动窗口）。
  - `openidea.exe --cli <alpha> <beta>` 在隔离环境下失败：`launch.err` 为 `openidea: cannot reach OpenIDEA: 拒绝访问。 (os error 5)`，进程退出，隔离目录未创建应用数据。
  - 直接 `openidea.exe <alpha> <beta>`（`-WindowStyle Hidden`）在隔离环境下：隔离目录确实生成 `config/ai.l0ng.openidea`、`data/ai.l0ng.openidea`、`local_data/ai.l0ng.openidea`、`log/ai.l0ng.openidea`（证明四目录变量生效）；`launch2.out` 报 `cannot listen for the openidea command on \\.\pipe\openidea-a8bc8969acfa6333: 拒绝访问。 (os error 5)`，随后 `launch2.err` panic：`Failed to setup app: ... WebView2 error: WindowsError(Error { code: HRESULT(0x8000FFFF), message: "灾难性故障" })`，进程退出，日志落在 `target/openidea-test-0.1.61/log/ai.l0ng.openidea/openidea.2026-12-18.log`。沙箱不允许命名管道与 WebView2 窗口，因此真实 GUI 加载 0.8.7 与双项目联调**未完成/未验证**；未残留 openidea 进程。
  - 用户默认配置/插件关键文件核对：`settings.toml`、`recent.json`、`project-trust.json`、`plugins/state.json`、`plugins/grants.json`、`plugins/local.jrebel-integration/active` 均未被修改；默认本地缓存目录的 `EBWebView`/`index`/`jdtls` 在前后快照中出现时间戳变化（快照对比记录 `target/openidea-test-0.1.61/default-before.txt`），变化来源未完全确认（测试前已存在的 `msedgewebview2` 进程仍存活，隔离实例自身数据落在隔离目录），关键配置与插件文件未变。
- 供主人在普通交互会话验证的准确方法与风险见 `target/openidea-test-0.1.61/README.txt`：确认无 OpenIDEA 进程后，将四个 `OPENIDEA_*_DIR` 指向该隔离目录、直接运行 `D:\dev\OpenIDEA\openidea.exe` 并传入两个夹具项目路径；在隔离实例插件页同意 0.8.7 权限后检查 active=0.8.7 与双项目独立状态；因 release 单实例锁不随目录变量隔离，严禁与主人现有 IDE 同时运行；仅结束自己启动的隔离进程。

## 0.8.8 预览版：编译可靠性（2026-12-18）

- 改动前备份：`target/backup-0.8.7`（含旧 0.8.7 `release/echo-hot-reload-0.8.7.oiplugin`、`release/echo-agent-0.8.7.jar`、旧 `dist/plugin.wasm`、旧 `dist/echo-agent.jar`）；旧 `release` 清单对照 `target/backup-before-0.8.7-20261218-140841/release-hashes-before.txt`。构建时旧 `dist/echo-agent.jar` 再次被占用（`java.nio.file.AccessDeniedException`，日志 `target/build-0.8.8-first-failure.log`），将原 `dist` 移入 `target/backup-0.8.7/dist-original-locked-0.8.8` 后从备份恢复再构建；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库，未修改 `target/openidea-src`、`vendor/` 或业务项目。
- 实现（行号见最终报告）：`src/auto.rs` 新增已配置 Maven 模块源/产物诊断（只有实际 Java 源文件才判定，空聚合与仅资源模块不误报）、保存时仅查相关模块、初始化/手动/编译失败与退出异常检查、诊断状态按项目隔离、修复串行配置与仅异常模块 `maven-status` 可恢复失效、复检/失败恢复/重试、复用忙态与修复期间保存合并；`src/fast.rs` 在 javac 退出 0 后核对目标 class 存在，否则回退 Maven 不得假报成功；`src/lib.rs` 新增 `repair` 运行配置（移除 `-T/--threads`、继承 profile 等参数，按异常模块追加 `-pl ... -am`）、面板异常模块/原因/「检查编译产物」/「一键修复」、`compile-check`/`compile-repair` 命令与面板动作；`plugin.toml` 增加隐藏命令并同步版本/描述；`settings.schema.json`、`README.md`、`CHANGELOG.md`、`docs/design.md` 同步 0.8.8。
- Maven compiler 3.11.0 核查（本地 `maven-compiler-plugin-3.11.0.jar` 的 `META-INF/maven/plugin.xml` 与实测）：`useIncrementalCompilation=true`（默认）检测到变化时重编全部源；`false` 只编译比 class 新或缺失对应 class 的 stale 源，且实测不重写 `inputFiles.lst`/`createdFiles.lst`。因此修复采用“仅备份并清空异常模块 `target/maven-status/maven-compiler-plugin/compile/default-compile/{inputFiles,createdFiles}.lst` 后默认 incremental 串行 `compile`”，实测日志出现 `Changes detected - recompiling the module! :source` 并重新生成增量列表。
- 自动化：`cargo test --locked`（含离线）→ **104 passed; 0 failed**；新增回归覆盖资源空目录、目录缺失、空聚合不误报、保存仅查相关模块、修复成功/失败与重试、重复点击忙态、修复期间保存合并、调试交接同批一次、自动开关保持、项目隔离、javac 退出 0 缺 class 拒绝成功。新增真实面板异常 HTML（由 `Integration::render` 输出）：`target/ui-check/panel-compile-issues-0.8.8.html`，包含异常模块 `app`、`classes 目录不存在` 与 `compile-repair`/`compile-check` 按钮。`tests/compile-reliability-maven.ps1`（临时多模块 Maven 工程：`agg` + `common` + `app` + `resources-only`，离线 Maven 3.9.4 / compiler plugin 3.11.0）：`MAVEN_BASELINE_OK`、`MAVEN_LOST_CLASS_OK`、`MAVEN_REPAIR_RESTORE_OK app_class_restored=true unrelated_common_unchanged=true backup_present=true`、`MAVEN_REPAIR_FAILURE_OK false_success=false retry_available=true`、`MAVEN_REPAIR_RETRY_OK app_class_restored=true`、`COMPILE_RELIABILITY_MAVEN_PASS`（日志 `target/compile-reliability-maven-script.out.log`）。
- 宿主能力核查：检查 `target/openidea-src`、`target/openidea-evidence`（含 `src__platform__actions.ts`、`src__features__plugins__runtimeUi.tsx`、`crates__ide-host__src__plugins__api__mod.rs`、`vendor/openidea-plugin/src/host.rs`）：未发现 `hotswap.ts` / `actions.ts` 或 `built: true` 命令参数；宿主插件 `run.start` 仅接收 config id、附加 args 与 `RunStartOptions{debug, output_mode}`，`debug.reloadChangedClasses` 仅 `execute_command(id, arg)`，不猜测 API，保持快速编译成功与 Maven 成功各仅一次交接、产物异常禁止交接。
- 构建与解包：`build.ps1` 日志 `target/build-0.8.8.log` 显示脚本内 `cargo test --locked` **104 passed; 0 failed**、release wasm 编译完成、`Package created: ...\release\echo-hot-reload-0.8.8.oiplugin`（工具包装未保留退出码字段；以日志完成路径与产物为准）。解包到 `target/verify-0.8.8` 共 **21** 个文件；除构建后才追加的本节 `VERIFICATION.md` 外，包内 `plugin.toml`（version 0.8.8）、`settings.schema.json`、`dist/plugin.wasm`、`dist/echo-agent.jar`、`dist/OPENIDEA-SDK-LICENSE`、`README.md`、`CHANGELOG.md`、`docs/design.md`、`icons/*`、`THIRD_PARTY_NOTICES.md` 与仓库 SHA-256 逐项一致（`RESOURCE_MISMATCH=0`）。
- 最终产物：`release/echo-hot-reload-0.8.8.oiplugin` **359,810 B** SHA-256 `db341400c2da7869edfdfcd99c978bfbd959cf9bc90d8004f4f3a5384a63beca`；`release/echo-agent-0.8.8.jar` **17,556 B** SHA-256 `8d3c1dc967d92410166114e8bf2fde57ddf78569b6ab789eb48d7be37093217c`（与 `dist/echo-agent.jar`、解包后一致）；`dist/plugin.wasm` **722,711 B** SHA-256 `8c4cdbff0013cbf86516eee47ebe61c444f7f5717a7c6761b5aebd3ae026bd82`（与解包后一致）；异常面板 HTML **20,771 B** SHA-256 `c0293d3634fccd80d80658f43e4037cb78a6e1d572454c004af6cd6a6547d2d6`；Maven 实测日志 SHA-256 `dfeca3999f4959295b1531386db2f27e7cd4a32ac59bd6aa36ffeb599d515c66`。旧 `release` 与 0.8.7 记录一致：16 个历史文件 `OLD_SAME=16 OLD_CHANGED=0 OLD_MISSING=0`，0.8.7 两件哈希保持 `b5870f96…` / `350cdd25…`，仅新增 0.8.8 两件。
- 618 组工具栏条件组合：用解包后 `target/verify-0.8.8/plugin.toml` 经 `target/ui-check/extract-toolbar-manifest.py` 生成 `target/verify-0.8.8/manifest-mainmenu-0.8.8.json`，运行宿主 `context.ts` 原求值器 `verify-toolbar-when.mjs`：**618 组，failed: 0**，`defaultButtons=["run-idle","compile-idle","auto-toggle-unknown"]`、`defaultAutoUnknownNotOff=true`、`hiddenVariants=true`（`target/verify-0.8.8/toolbar-when-result-0.8.8.json`）。`tests/run-regression.ps1 -Jar target/verify-0.8.8/dist/echo-agent.jar -Updates 100` 最终重跑全部通过：`METHOD_UPDATES_OK updates=100 failures=0`、结构变更/恢复、同批好坏类、双项目隔离、离线 Spring 成功/失败回执、`TOOLBAR_618_OK cases=618 failed=0`、`REGRESSION_COMPLETE jar_sha256=8d3c1dc967d92410166114e8bf2fde57ddf78569b6ab789eb48d7be37093217c`（日志 `target/run-regression-0.8.8.out.log`）；中间一轮曾出现离线 Spring 夹具偶发 `refresh_skipped`，原样重跑通过，未改夹具代码。
- 未验证限制：未在真实 OpenIDEA 0.1.61 会话安装 0.8.8 或做真实 GUI 点击/双窗口实拍；Maven 修复链路通过插件 Rust 回归与独立多模块 Maven 脚本验证，未在真实宿主内触发运行配置；诊断以 Java 源文件对应顶层 class 是否存在判断，不扫描未知生成器/注解处理器产物，也不归因 class 是被谁删除；宿主前端为稀疏检出，`built:true` 与 `hotswap.ts`/`actions.ts` 的核查见下方「0.8.8 纠偏」。

## 0.8.8 纠偏（2026-12-18）

- 改动前备份：`target/backup-before-0.8.8-fix-20261218-152225`（含改动前 `src`、`dist`、旧 0.8.8 两件 release、`README.md`、`VERIFICATION.md` 与旧哈希清单）；构建时旧 `dist/echo-agent.jar` 再次被占用，将原 `dist` 移入备份 `dist-original-locked-0.8.8-fix2` 后从备份 `dist` 恢复再构建；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库，未修改 `target/openidea-src`、`vendor/`、OA 项目或其他业务项目。
- 诊断 reactor 纠偏（`src/auto.rs` 第 417-452、477-533 行）：新增只读解析项目根 `pom.xml` 与递归模块 POM 的 `reactor_modules`，用已有 `without_xml_comments` 去除 XML 注释后收集 `<module>`，仅对实际参与 reactor 的已配置模块判定缺 class；OA `ruoyi-modules/pom.xml` 中被注释的 `ruoyi-generator` 不再导致正常编译永远判为失败。根 POM 不存在/不可读时返回 `None` 沿用旧行为，避免无 POM 的测试与手工场景误跳过。
- 修复状态与忙态纠偏（`src/auto.rs` 第 315、711、1075、1687 行）：重新同步、项目关闭、普通编译开始及修复启动失败时清除 `repair_modules`，避免旧异常模块列表残留；`repair` 每次重新诊断生成当前模块列表并只清空选中模块增量状态，`repair_maven_args` 仍移除全部 `-T/--threads`、`-pl/--projects/--also-make` 后仅追加单个 `-pl ... -am`。新增回归 `diagnose_skips_modules_commented_out_of_parent_reactor_pom`、`repair_uses_only_current_abnormal_modules_and_single_pl_without_stale_cache`、`repair_host_refusal_restores_backups_and_clears_busy_state_for_retry`（第 2640、2796、2845 行）；`cargo test --locked` → **107 passed; 0 failed**（日志 `target/cargo-test-fix.log`）。
- 宿主前端稀疏检出核查（只读 `git -C target/openidea-src show HEAD:<path>`，`HEAD=5324625f6a630531c402a80c2039ddce4baff368`；未改 `target/openidea-src`、未全库 grep）：
  - `HEAD:src/platform/actions.ts` 实际仅 **366 行**，不存在任务所指第 862-885 行；`executeAction(id, arg)` 在第 314-316 行，经 `runAction` 在第 343 行调用 `action.run({ctx, arg})`，该文件没有 `built` 处理逻辑。
  - `HEAD:src/features/debugger/hotswap.ts` 共 635 行；`ReloadOptions.built?: boolean` 在第 192-197 行，`reloadChangedClasses` 在第 204-207 行；`built:true` 仅由内部 `onJavaBuildCompleted` 在 IDE 构建完成回调中传入（第 562-584 行，第 570/582 行），菜单动作 `debug.reloadChangedClasses` 在第 78 行不带参数；未发现动作处理器把外部 `arg` 解析为 `built:true` 的证据。
  - `HEAD:src/features/plugins/runtimeUi.tsx` 第 775-802 行：插件 `executeCommand` 事件对插件声明命令调用 `runCommand(..., e.arg, ...)`，对内置动作调用 `executeAction(e.id, e.arg)` 后回执；未暴露 `built` 选项给插件。因此 `built:true` 确为宿主 IDE 构建完成路径的内部选项，但不能确证能经插件 `host::execute_command("debug.reloadChangedClasses", ...)` 传入，保持一次交接、不套用该捷径；具体限制为插件无法声明“已由外部 Maven 同源等效编译完成”，仍由宿主动作自行执行构建/重定义路径。
- OA 日志只读核查：读取 `C:\Users\admin\AppData\Local\ai.l0ng.openidea\logs\openidea.2026-12-18.log`（未改 IDE/项目，仅提取相关时间与路径行）；2026-12-18T07:18:34Z（本地 15:18:34）第 39193-39269 行为 jdtls 自动构建失败：`AutoMapperProcessor` 报 `Unable to create compilation unit on disk: .SysTenantVoToTenantListVoMapper__13.java`，随后 `NullPointerException`（`ArrayDeque`/`ReadManager`）与 `Errors occurred during the build. server=ServerId(3) generation=1`。该日志全天 0 次出现 `ruoyi-admin`，没有 `ruoyi-admin/target/classes` 43 个 class 变 0 的显式删除/清理记录；只读文件检查显示该目录当前 `.class` 为 **0**、子目录与资源文件修改时间为 **15:18:34**，`.echo-agent/status.json` 修改时间为 14:48:34 且 state=stopped。结论：日志只能证明 15:18:34 附近 jdtls 构建失败，不能证明 class 删除者或 43→0 事件本身，不作归因。
- 构建与重打包：`build.ps1`（日志 `target/build-0.8.8-fix.log`）内 `cargo test --locked` **107 passed; 0 failed**、release wasm 编译完成并生成 `release/echo-hot-reload-0.8.8.oiplugin`；`tests/compile-reliability-maven.ps1` 重跑通过：`MAVEN_BASELINE_OK`、`MAVEN_LOST_CLASS_OK`、`MAVEN_REPAIR_RESTORE_OK app_class_restored=true unrelated_common_unchanged=true backup_present=true`、`MAVEN_REPAIR_FAILURE_OK false_success=false retry_available=true`、`MAVEN_REPAIR_RETRY_OK app_class_restored=true`、`COMPILE_RELIABILITY_MAVEN_PASS`（日志 `target/compile-reliability-maven-script-fix.out.log`）。`dist/plugin.wasm` 725,534 B SHA-256 `a065f917dbd5fadce65610f63485dca1a9f7acc21379275be459dfa613221bf6`；`dist/echo-agent.jar` 与 `release/echo-agent-0.8.8.jar` 均 17,556 B SHA-256 `b916600b26284ff06e241d7ae1e5d9aaeea5a21445079a6c356fd4fa079761f3`；异常面板 HTML 仍为 20,771 B SHA-256 `c0293d3634fccd80d80658f43e4037cb78a6e1d572454c004af6cd6a6547d2d6`。旧 release 历史文件逐项哈希保持不变（含 0.8.7 两件 `b5870f96…`/`350cdd25…`），仅更新 0.8.8 两件。
- 未验证限制：仍未在真实 OpenIDEA 0.1.61 会话安装/触发修复配置或做 GUI 实拍；OA 事件仅只读日志/文件核对，不修改项目、不重跑 OA 编译；`built:true` 传入能力未确证，保持不依赖该捷径。
- 最终产物（重打包后）：`release/echo-hot-reload-0.8.8.oiplugin` **369,712 B** SHA-256 `598d9b50b82329d582b1ea6a4a99c430b9142c14e976028717bd0a7b77f5800d`；`release/echo-agent-0.8.8.jar` **17,556 B** SHA-256 `b916600b26284ff06e241d7ae1e5d9aaeea5a21445079a6c356fd4fa079761f3`。包内 `VERIFICATION.md` 为本节追加最终产物哈希行前的版本，其余包内文件与仓库当前文件一致。

## 0.8.8 最终定位（只读核查，2026-12-18）

- 改动前备份：`target/backup-before-0.8.8-final-20261218-153420`（含当前 `src`、`dist`、`release`、`README.md`、`VERIFICATION.md`、`plugin.toml`、`build.ps1`、当前产物哈希与只读核查摘录）。本轮**未改任何源码/配置/产物**，只追加本节记录；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库，未修改用户 IDE 设置或 OA 项目。源码未变，因此未重新测试/打包；核对 `release/echo-hot-reload-0.8.8.oiplugin` `598d9b50…`、`release/echo-agent-0.8.8.jar` `b916600b…`、`dist/plugin.wasm` `a065f917…`、`dist/echo-agent.jar` `b916600b…` 与上节一致。
- 同一时间 jdtls 日志（只读 `C:\Users\admin\AppData\Local\ai.l0ng.openidea\logs\openidea.2026-12-18.log`，摘录 `target/0.8.8-final-jdtls-log.txt`）：本地 15:22:01 仅索引快照，15:22:10 无 jdtls 行；15:23:35（UTC 07:23:35）连续 3 条为 `Unable to create compilation unit on disk: .SysTenantVoToTenantListVoMapper__14.java in pkg fragment:`、`Problems occurred when invoking code from plug-in: "org.eclipse.core.resources"`、`Errors occurred during the build. server=ServerId(3) generation=1`。日志可证明 15:23:35 jdtls 注解处理/构建失败，但不能证明 class 删除者或 43→0 事件本身，不作归因。
- 宿主按项目关闭 Java 自动构建/注解处理/隔离输出核查（只读 `target/openidea-src` HEAD `5324625f…` 与已安装 JDT LS 1.63.0 jar）：
  - 自动构建确切键为 `java.autobuild.enabled`（`languages/java.toml` 第 64 行默认 `true`；JDT LS `Preferences.AUTOBUILD_ENABLED_KEY`、`Preferences.update` 读取该键）。宿主 `crates/ide-sdk/src/apply.rs` 第 1974/1992 行 `server_protocol_overrides` 把语言服务器设置合并进 `cfg.settings`，`crates/ide-lsp/src/handler.rs` 第 984 行 `all_settings` 原样下发；`crates/ide-lsp/src/server.rs` 第 294-301 行仅在宿主临时挂起时强制 `false`。设置作用域：全局 `settings.toml` 或项目 `.openidea/settings.toml`（`crates/ide-workspace/src/settings.rs` 第 73-100 行 `USER_ONLY` 未排除 `languageServers`）。项目文件写法：`[languageServers.jdtls.settings.java.autobuild]` + `enabled = false`。本轮未写入用户设置或 OA。
  - 注解处理：JDT LS 仅暴露 Gradle 的 `java.import.gradle.annotationProcessing.enabled`；Maven APT 由 `StandardPreferenceManager` 在 DefaultScope 强制 `org.eclipse.m2e.apt.mode=jdt_apt`（`m2e.apt.core` 的 `PreferencesConstants.MODE`，可取 `disabled`/`jdt_apt`/`maven_execution`），宿主未把该 Maven APT 开关映射为项目设置。
  - 输出隔离/委派：`[projectStructure] compilerOutput` 或 `[projectStructure.modules.<模块>] compilerOutput` 经 `crates/ide-lsp/src/jdtls.rs` `configure_project_structure` 映射为 `java.project.outputPath`；`[languages.java.maven] delegateBuild = true`（默认 `false`，项目作用域允许）让 IDE 构建/运行走 Maven，但 `crates/ide-host/src/ops/java.rs` 第 153、233 行说明 jdtls 仍会为诊断持续构建并在 JDT 注解处理失败时回退 Maven，不等同于关闭 jdtls 自动构建。上述宿主设置均需主人决定/操作，插件本轮不擅自修改。
- 真实命令实现核查（`target/actions-head.ts` = `git -C target/openidea-src show HEAD:src/features/debugger/actions.ts`）：
  - 第 862-885 行：`debug.reloadChangedClasses` 确实解析对象参数 `arg.configId`、`allowBuildErrors`、`built`、`classFiles`、`outputDirs`，但前提是 `typeof arg === "object"`；第 874 行始终调用 `reloadChangedClasses(true, {...})`。
  - 插件 `host::execute_command(id, arg: Option<&str>)`（`vendor/openidea-plugin/src/host.rs`）只能传字符串；宿主事件 `PluginEvent::ExecuteCommand { arg: Option<String> }`（`crates/ide-host/src/plugins/api/mod.rs` 第 2928/2962 行）到前端 `answerCommand` 原样 `executeAction(e.id, e.arg)`（`src/features/plugins/runtimeUi.tsx` 第 793 行），不会 JSON.parse 成对象。因此插件无法传入 `built:true` 对象。
  - 即使可传入，`hotswap.ts` 第 242、262 行只对 `java-analyzer` 会话在 `built + configId + outputDirs/classFiles` 时跳过构建；`java-debug`/jdtls 会话仍走第 304 行 `commands.javaBuildWorkspace`，且本插件 Debug 引擎使用 `java-debug`（`languages/java.toml`）。结论：现有宿主动作无法避免 jdtls 重复编译，保持 `src/auto.rs` 第 1666 行 `None` 交接，未改代码。
- `compile-repair` 运行配置缓存核查：宿主 `HostWorkspace::run_configuration`（`crates/ide-host/src/plugins/api/workspace.rs` 第 58 行）从 `run_detection().detect` 的 `shared.run_configurations` 动态缓存取配置；缓存由 `crates/ide-host/src/plugins/execution.rs` 第 345 行 `refresh_run_configurations` 在列出运行配置（`ops/run.rs`）时刷新，或由宿主 API 1.24 `run.refresh-configurations` 刷新，插件 SDK `vendor/openidea-plugin` API 1.22 未暴露该方法。`start_run` 在解析后执行 `run.args.extend(args)`（`crates/ide-host/src/plugins/api/mod.rs` 第 2314 行），所以 `src/auto.rs` 传给 `repair` 的 `-pl <异常模块> -am` 追加参数不会被缓存丢弃；但 `repair` 基础参数来自上次刷新时 `Integration::configurations` 的输出（`src/lib.rs` 第 931/946 行），若修改项目编译参数后未刷新运行配置/重载插件，基础参数可能过期。现有保存/迁移提示已要求重载插件（`src/lib.rs` 第 1181/1214/1331/1346 行）；受允许改动范围限制未改 SDK/宿主，无代码修复。

## 0.8.9 预览版：Debug 目标 JAR 缺失先打包并校验（2026-12-18）

- 改动前备份：`target/backup-before-0.8.9-20261218-154924`（含 `src`、`plugin.toml`、`Cargo.toml/lock`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`docs`、`build.ps1`、`dist`、`release` 与 `release-hashes-before.txt`；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库）。首次 `build.ps1` 因旧 `dist\echo-agent.jar` 被占用失败（`AccessDeniedException`），按既有做法将原 `dist` 移入备份 `dist-original-locked-0.8.9` 并从备份恢复后重跑成功。
- 只读现场核查（未改 OA/用户 IDE，未启动服务）：
  - 用户插件 active 指针为 `0.8.8`（`%APPDATA%\ai.l0ng.openidea\plugins\local.jrebel-integration\active`，previous=`0.8.5`），`grants.json` 记录版本 `0.8.8`；安装目录 `0.8.8\dist\plugin.wasm` SHA-256 前缀 `A065F917…` 与仓库构建前 `dist/plugin.wasm` 一致。插件项目 storage 目录在当前沙箱读取被拒（`Access denied`），未尝试绕过；OA 已保存配置的非敏感字段沿用 0.8.8 记录的 `engine=debug, launch=java, pom=ruoyi-admin/pom.xml`。
  - OA 项目 `D:\workspace\back\oaV2-server`：`ruoyi-admin/pom.xml` 为 `artifactId=oaV2-server-admin`、`packaging=jar`、父 POM `oaV2-server`；`ruoyi-admin/target/oaV2-server-admin.jar` **不存在**（`OA_JAR_EXISTS=False`，`target` 下仅 `classes/generated-sources/maven-status/test-classes` 等目录，`target/classes` 当前 43 个 `.class`）。`.idea/workspace.xml` 第 46-47 行为 `explicitlyEnabledProfiles=local`、`explicitlyDisabledProfiles=prod,dev,supplierProd`；`.openidea/settings.toml` 禁用 jdtls 自动构建；`.echo-agent/status.json` 为 `mode=refresh-only,state=stopped`。
  - 插件运行入口差异：插件面板按钮与右上角 mainToolbar 均经 `Integration::run_command("run"/"run-idle"/...)`（`src/lib.rs` 第 1153、1234 行），可在调用 `host::start_run("app")` 前拦截；宿主 Run 面板/绿色调试按钮直接启动缓存配置时只向插件发送启动后的 `run-started`/`run-exited` 事件（SDK `Plugin` trait `vendor/openidea-plugin/src/lib.rs` 第 363 行无 pre-run 钩子；`wit/events.wit` 第 44-46 行仅 run-started/run-exited），插件无启动前拦截能力，需目标 JAR 已存在或先手动运行打包配置。
  - SDK 与宿主约束：`host::read_file`/`read_bytes` 单次上限 16 MiB（`vendor/openidea-plugin/src/host.rs` 第 2758、2763、2779 行；`wit/fs.wit` 第 23、27、40 行），因此目标核实只用 `exists/stat`，不读取大 JAR；`PluginRunConfiguration` 含 `cwd` 字段（`vendor/openidea-plugin/src/execution.rs` 第 79-87 行），插件配置统一 `cwd=Some(root)`（`src/lib.rs` 入口闭包），且 `-jar` 内相对 JAR 路径在插件侧按项目根解析核对。
- 实现（关键行号）：
  - `src/auto.rs` 第 195-286 行：`resolve_project_jar` 将 `-jar` 路径按项目根解析（拒绝 `..`/外部绝对路径/控制字符）；`managed_java_jar` 仅接受 `engine=debug && build_tool=mvn && launch=java` 且路径位于已配置模块 `target/*.jar`；`uses_managed_debug_jar` 同时覆盖原有 `maven-boot`；`debug_jar_display_paths` 输出项目根解析后的绝对路径。
  - `src/auto.rs` 第 344-427 行：`needs_package` 对 `launch=java` 检查 `jar_stale` 或 `p.exists`，`start_package`/`prepare_debug_launch` 对两类托管 JAR 统一串行打包；`src/auto.rs` 第 1514-1575 行：`package` 退出 0 后先 `debug_jar_exists`（`exists/stat`，不读 JAR）核实真实目标存在，缺失或失败时清 `start_after_package`、保持 `jar_stale`、提示准确路径并给出 `重新运行`（`run`）重试入口；仅目标存在且 `start_after_package` 时启动一次 `app`，`!current` 时继续重打而不误启动。
  - `src/lib.rs` 第 935、977-986 行：`package_maven_args` 仅把 `compile` 目标替换为 `package`，保留 `-pl/-am` 模块选择、`-P` Maven profile 与其它参数；`src/lib.rs` 第 1234 行把托管 Debug JAR 判定传给 `run_blocked`，打包中再次点击运行补记启动意图；`src/lib.rs` 第 1585-1586 行为 `Fat Jar/打包` 失败文案提供 `重新运行` 面板动作。
  - `src/auto.rs` 第 1220、1661、1732 行：`launch=java` 编译成功只记录 `jar_stale`/`compile_seq`，普通 compile 不拉起 `package`（`maven-boot` 原有编译后后台重打保留）；`src/auto.rs` 第 1621 行 app 退出补打仍仅 `maven-boot`。
  - 测试：`src/auto.rs` 第 2308、2373、2407 行新增 OA 式缺失 JAR 打包→退出 0 缺目标不启动并提示准确路径→重试→补齐目标后仅启动一次、外部/手选 JAR 不替换不打包、普通 compile 不强制打包；`src/lib.rs` 第 2976 行新增面板/工具栏命令变体 `run-idle`/`run-preparing`/`run-running` 全链路回归；既有 0.8.8 编译修复与 0.8.7 失败恢复/多项目隔离测试全部保留。
  - 版本同步 0.8.9：`Cargo.toml`、`Cargo.lock`、`plugin.toml`、`settings.schema.json`、`src/echo.rs` 示例版本/测试固定版本、`README.md`、`CHANGELOG.md`、`docs/design.md` 与 `src/lib.rs` UI 检查文件名同步。
- 验证命令与结果：
  - `cargo test --locked`（PATH 含 `C:\Users\admin\.cargo\bin`）：**111 passed; 0 failed**（含新增 4 项与既有 107 项回归；`build.ps1` 内再次运行同样 **111 passed; 0 failed**）。
  - `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\build.ps1`（PATH 含 cargo 与 `D:\dev\Jdk17\bin`）：退出码 0，`Package created: ...\release\echo-hot-reload-0.8.9.oiplugin`；解包到 `target/verify-0.8.9` 共 **21** 个文件，除构建后才追加的本节 `VERIFICATION.md` 外，包内脚本与仓库当前文件 SHA-256 逐项一致（`RESOURCE_MISMATCH=0`）。
  - 最终产物：`release/echo-hot-reload-0.8.9.oiplugin` **371,917 B** SHA-256 `e8676fa84321820112733bae096abb4fdeef1a5896432d3b606c90a4bf6f3b32`；`release/echo-agent-0.8.9.jar` **17,556 B** SHA-256 `795a4a1d9747fac65ea2e604381b66e1d58c96f935517dd17d056fe4e67277ab`（与 `dist/echo-agent.jar`、解包后一致）；`dist/plugin.wasm` **734,649 B** SHA-256 `1426cb804b6c26f18ef64c9bea15730d5340b9dd310da466c3405a0cc7c26f2b`（与解包后一致）。历史 release 20 个文件逐项与备份哈希清单一致（`OLD_SAME=20 OLD_CHANGED=0 OLD_MISSING=0`），仅新增 0.8.9 两件。
- 未验证限制：未在真实 OpenIDEA 0.1.61 会话中安装/重载 0.8.9、未做 GUI 实拍或真实 OA 启动；未修改 OA、用户 IDE、宿主源码或数据库，未启动任何服务；宿主直接运行缓存配置无拦截能力，已在 README/design 说明。包内 `VERIFICATION.md` 为追加本节与最终哈希前的构建时版本。

## 0.8.9 纠偏：本地启动准备 package 串行与跳过测试源码编译（2026-12-18）

- 改动前备份：`target/backup-before-0.8.9-fix-20261218-155700`（含修改前 `src`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`plugin.toml` 与 `release-hashes-before.txt`；未提交、未推送、未安装、未重启 OpenIDEA、未操作数据库，未修改 OA/用户项目与 IDE 旧包，未递归扫描用户目录）。
- 现场依据（任务单实测）：OA 使用插件默认 `-DskipTests package` 时因 `InspectionLookupQueryTest` 引用不存在方法 `testCompile` 导致测试编译失败；手动 `-Dmaven.test.skip=true package` 成功且启动 JAR 校验通过。因此本地启动准备 `package` 需要同时跳过测试源码编译，而不是只跳过测试执行。
- 实现（关键行号见最终报告）：
  - `src/lib.rs`：默认编译参数移除 `-T 1C` 改为串行；`package_maven_args` 移除 `-T/--threads` 形式并行标志、替换 `compile` 为 `package`，无 `compile` 时追加 `package` 不覆盖末尾参数；仅当参数含 `-DskipTests` 或 `-DskipTests=true`、未显式设置 `maven.test.skip` 且无明确测试意图（`-DskipTests=false`、`-Dmaven.test.skip=false`、`-Dtest=...`）时在 `package` 前补 `-Dmaven.test.skip=true`，保留原参数；`debug` 首次无 JAR 时 `maven-boot` 按 POM 推导预期 fat jar（`finalName` → `artifactId-version` → `artifactId` → 目录名），`launch=java` 的项目内 `-jar` 归一为项目根相对路径，保证启动路径与打包后校验路径一致。
  - `src/auto.rs`：`debug_jar_exists` 对 `maven-boot` 使用与启动配置相同的 `debug_launch_jar` 目标路径；`managed_java_jar` 供 `configs` 复用路径规范化；原有 `prepare_debug_launch`/`package` 退出校验/防重逻辑保留。
  - 文档：`README.md` 与 `CHANGELOG.md` 的 0.8.9 章节补充上述参数、串行、跳过测试源码编译与首次无 JAR 路径一致性说明。
- 自动化回归：`cargo test --locked --offline` → **113 passed; 0 failed**（新增 `package_args_are_serial_skip_test_compile_and_preserve_explicit_intent`、`first_missing_jar_launch_path_matches_package_target`，更新串行/打包参数断言；覆盖参数保留与测试意图、无 compile 追加、运行入口与重复启动防护）。
- 构建与解包：首次 `build.ps1` 因旧 `dist\echo-agent.jar` 被占用失败（`AccessDeniedException`，与 0.8.9 前次相同），按既有做法将原 `dist` 移入 `target/backup-before-0.8.9-fix-20261218-155700/dist-original-locked-0.8.9-fix` 并从备份恢复后重跑成功；`build.ps1` 内 `cargo test --locked` **113 passed; 0 failed**，退出码 **0**，`Package created: ...\release\echo-hot-reload-0.8.9.oiplugin`。解包到 `target/verify-0.8.9-fix` 共 **21** 个文件，包内 `plugin.toml`（version `0.8.9`）、`settings.schema.json`、`dist/*`、全部 `icons/*`、`docs/*`、`README.md`、`CHANGELOG.md`、`THIRD_PARTY_NOTICES.md` 与仓库 SHA-256 逐项一致（`RESOURCE_MISMATCH=0`）；包内 `VERIFICATION.md` 为追加最终哈希前的构建时版本。
- 最终产物（覆盖前节 0.8.9 旧哈希）：`release/echo-hot-reload-0.8.9.oiplugin` **376,730 B** SHA-256 `1fa7f4b02650284a77ba3f7249edee4b88d20c1ea4c3fb87630f64ad30c48b29`；`release/echo-agent-0.8.9.jar` **17,556 B** SHA-256 `6499de6a53982857b4a6ae52ef8c97296792a604f15bdbfec0dfaa55233a8033`（与 `dist/echo-agent.jar`、解包后一致）；`dist/plugin.wasm` **738,474 B** SHA-256 `9cf6952669f5e90585b9953bbea4b6c4f1ae4d216f7d4bf913553f014eaf447c`（与解包后一致）。旧 release 历史 20 个文件逐项与备份哈希清单对比 **OLD_SAME=20 OLD_CHANGED=0 OLD_MISSING=0**，仅更新 0.8.9 两件。

## 0.8.10 预览版：同名迁包残留旧 class 引发 Spring 重复 Bean（2026-12-18）

- 改动前备份：`target/backup-before-0.8.10-20261218-170411`（含修改前 `src`、`docs`、`tests`、`plugin.toml`、`Cargo.toml/lock`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`build.ps1`、`dist`、`release` 与 `release-hashes-before.txt`；未提交、未推送、未安装、未修改 OA/用户 IDE、未启动业务服务、未操作数据库）。
- 实现：
  - `src/fast.rs`：新增源码 `package` 声明解析（跳过行/块注释、识别无包、异常声明返回 Uncertain 不删）、按声明路径计算 class、保留旧目录路径 `path_class_rel`；`verify_outputs` 改为核对本次源码声明路径 class，声明无法确认时不得视为成功。
  - `src/auto.rs`：诊断以 `package` 声明为准；仅当源码目录旧包路径 class 存在、声明包不同且没有合法旧包同名源码时报告同名迁包残留，扩展 `CompileIssue` 记录旧/新路径；合法同名、生成源码、内部类、注释、无包与无法确认不误报。手动检查、Echo 面板运行前 `preflight_run`、打包前 `start_package` 均阻塞异常并展示模块与新旧路径；fast javac 与 Maven 编译成功路径均复检并拦截宿主重定义交接；保存检查仍只查相关模块。
  - 一键修复仅在用户确认后仅备份旧 class 字节到 `.echo-agent/repair-backup/*.hex`（弹窗明确选中模块 `target` 会被清空），对严格校验的本次迁包模块动态追加 `-pl <迁包模块> clean`（无 `-am`、无全局 clean、不删用户文件；混合问题只 clean 确认迁包模块，无可靠范围拒绝）；清理成功后单独启动普通修复 `-pl <全部异常模块> -am compile` 重建含依赖，复检通过后重打启动 JAR、保留 `jar_stale` 防复用脏包；失败恢复增量状态、不误报、可重试。
  - `src/lib.rs`：新增 `repair-clean` 运行配置；基础配置只保留 profile/跳过测试等无副作用参数（`repair_clean_maven_args` 剥离 clean 与 compile/package/install/deploy 等生命周期目标），宿主直接运行不触发清理；普通 `repair_maven_args` 也剥离 clean；`run` 命令在启动/打包前调用 `preflight_run`；同步版本引用与面板 HTML 测试文件名。
  - `plugin.toml`、`Cargo.toml/lock`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`docs/design.md` 同步 0.8.10；新增真实复现脚本 `tests/stale-package-maven.ps1`。
- 自动化回归：`cargo test --locked` → **125 passed; 0 failed**（新增声明解析/注释/无包/无法确认、fast 声明路径校验、同名迁包诊断区分、运行/打包前拦截、确认后备份与受限 `-pl` clean、混合问题仅 clean 迁包模块后普通 `-pl 全部异常模块 -am`、不可靠/聚合范围拒绝、clean 失败重试、清理成功后重打 JAR、退出 0 拦截交接、基础配置无 clean、实际渲染同名迁包面板 HTML）。
- 真实临时 Maven + Spring Boot 同名 Bean 复现（`tests/stale-package-maven.ps1`，多模块 common→app、离线仓库 Spring Boot 2.7.18，日志 `target/stale-package-maven-secure.out.log`）：`STALE_BASELINE_OK beans=1 class=old`；`STALE_REPRO_CLASSES_OK old_and_new=true`；`STALE_DUPLICATE_BEAN_REPRO_OK jar_contains_old_and_new=true`；宿主直接运行无目标基础参数 `MVN_DIRECT-BASE_STATUS=FAILURE` 且 `STALE_DIRECT_BASE_NO_CLEAN_OK`；备份旧 class 后受限 `-pl app clean`（`MVN_REPAIR-CLEAN_STATUS=SUCCESS`，`STALE_RESTRICTED_CLEAN_OK old_removed=true common_unchanged=true`）；旧缺陷 `-pl app clean compile` 无 `-am` 在未安装依赖时 `MVN_OLD-CLEAN-COMPILE_STATUS=FAILURE`、`STALE_OLD_CLEAN_COMPILE_FAILED_OK missing_dependency=true`；普通 `-pl app -am compile` 成功 `STALE_NORMAL_REBUILD_WITH_AM_OK new_present=true old_absent=true`；重打包后仅含新 class `STALE_FIXED_BEAN_OK beans=1 class=new jar_only_new=true`，最终 `STALE_PACKAGE_MAVEN_PASS`。
- 编译可靠性真实 Maven 回归（`tests/compile-reliability-maven.ps1`，日志 `target/compile-reliability-secure.out.log`）：`MAVEN_BASELINE_OK`、`MAVEN_LOST_CLASS_OK exists=False`、`MAVEN_REPAIR_RESTORE_OK`、`MAVEN_REPAIR_FAILURE_OK`、`MAVEN_REPAIR_RETRY_OK`、`COMPILE_RELIABILITY_MAVEN_PASS`。
- 构建与解包：首次 `build.ps1` 因旧 `dist\echo-agent.jar` 被占用失败（`AccessDeniedException`），按既有做法将原 `dist` 移入 `target/backup-before-0.8.10-20261218-170411/dist-original-locked-0.8.10` 并从备份恢复后重跑成功；`build.ps1` 内 `cargo test --locked` **121 passed; 0 failed**，退出码以日志出现 `Package created: ...\release\echo-hot-reload-0.8.10.oiplugin` 为准（Windows Start-Process 未返回 ExitCode）。解包到 `target/verify-0.8.10` 共 **21** 个文件，除构建后才追加本节的 `VERIFICATION.md` 外仓库 SHA-256 逐项一致（`RESOURCE_MISMATCH=0`）。
- 618 组工具栏条件组合：用解包后 `target/verify-0.8.10/plugin.toml` 提取 `target/verify-0.8.10/manifest-mainmenu-0.8.10.json`，运行宿主 `context.ts` 原求值器 `verify-toolbar-when.mjs`：**618 组，failed: 0**，`defaultButtons=["run-idle","compile-idle","auto-toggle-unknown"]`、`defaultAutoUnknownNotOff=true`、`hiddenVariants=true`（结果 `target/verify-0.8.10/toolbar-when-result-0.8.10.json`，SHA-256 `29699e223e369515447fde4f7418b51fc2076c6cd32beef21347d7d14117f838`）。
- 实际 render HTML 复验：`target/ui-check/panel-stale-package-0.8.10.html` **21,553 B** SHA-256 `065af4018f1d05a30f6962f7dfe70a1fbe9a597829a13f2a4d517ff91c6c079c`，含 `编译产物异常（1）`、模块 `app`、旧/新 class 路径、`data-action="compile-repair"` 与「一键修复」；`target/ui-check/panel-compile-issues-0.8.10.html` 20,771 B SHA-256 `c0293d3634fccd80d80658f43e4037cb78a6e1d572454c004af6cd6a6547d2d6`。
- 最终产物：`release/echo-hot-reload-0.8.10.oiplugin` **388,066 B** SHA-256 `41746ca86a93add60b847ae3da2d12f5bfbf491e639e47d32d84af0e22b887ed`；`release/echo-agent-0.8.10.jar` **17,556 B** SHA-256 `19a502b382ac351b2ee6d7bd7cdecf93560bcaefa7a07f1f9734deea1a820be2`（与 `dist/echo-agent.jar` 一致）；`dist/plugin.wasm` **766,349 B** SHA-256 `51838dab0c7ba89a461931536ec39effe357fe93dba31c72f8448b36a2a49e50`。旧 release 历史 22 个文件逐项与备份哈希清单一致（`OLD_SAME=22 OLD_CHANGED=0 OLD_MISSING=0`），仅新增 0.8.10 两件（release 共 24 个文件）。
- 未验证/未完成项：未在真实 OpenIDEA 0.1.61 会话中安装或 GUI 实拍 0.8.10；未修改 OA 或用户 IDE，未启动 OA/业务服务；宿主直接运行缓存配置仍无启动前拦截钩子（既有说明保留），但 `repair-clean` 基础配置已无 clean/生命周期目标，宿主直接点击不会清理。`src/auto.rs` 的模块级清理与 `-am` 重建流程已由临时真实 Maven+Spring 脚本验证，插件 UI 运行链路以 Rust MockHost 回归验证。

### 0.8.10 安全纠偏：基础配置去 clean 与清理后含依赖重建（2026-12-18）

- 本轮改动前备份：`target/backup-before-0.8.10-secure-20261218-171210`（含 `src`、`tests`、`dist`、`release`、`README.md`、`VERIFICATION.md`、`build.ps1`、`Cargo.toml/lock`、`plugin.toml`、`CHANGELOG.md`、`docs`、`settings.schema.json` 与 `release-hashes-before.txt`；未提交、未推送、未部署、未安装、未修改业务项目或用户 IDE、未操作数据库）。
- 改动范围：仅 `src/lib.rs`、`src/auto.rs`、`tests/stale-package-maven.ps1`、`README.md`、`VERIFICATION.md` 及构建产物目录 `target`、`dist`、`release`。
- 关键实现：
  - `src/lib.rs`：`repair_maven_args` 剥离 `clean`；`repair_clean_maven_args` 剥离 `clean` 及 `compile/package/install/deploy/test/verify/site` 等生命周期目标，基础配置只含 `-P...`/`-DskipTests` 等无副作用参数；`repair-clean` 运行配置由宿主直接运行时不含任何清理或构建目标。
  - `src/auto.rs`：`repair_clean_extra_args` 返回 `-pl <迁包模块> clean`；新增 `validate_repair_clean_modules`/`clean_module_path_ok` 拒绝空、空白、根、绝对/越界、排除/通配/逗号、选项注入、未启用、非本次确认、非 reactor 与聚合模块（pom packaging/含 modules）；混合问题只 clean 确认迁包模块，范围不可靠时直接报错且不启动、不备份；确认弹窗明确选中模块 `target` 会被清空、仅备份旧 class；清理退出成功后单独启动普通 `repair` 的 `-pl <全部异常模块> -am`，清理失败或后续启动失败清理忙态并可重试。
  - `tests/stale-package-maven.ps1`：改为多模块 `common -> app`，真实复现未 install 依赖时 `-pl app clean compile` 无 `-am` 失败、宿主直接运行基础参数不 clean、受限 `-pl app clean` 只清 app、普通 `-pl app -am compile` 成功、最终重打包仅含新 class 且 Spring 仅注册新 Bean。
- 验证命令与实际结果：
  - `cargo test --locked` → **125 passed; 0 failed**（日志 `target/cargo-test-0.8.10-secure.out.log`）。
  - `pwsh -NoProfile -File tests/stale-package-maven.ps1` → 退出码 0，输出 `STALE_DIRECT_BASE_NO_CLEAN_OK`、`STALE_BACKUP_OK`、`STALE_RESTRICTED_CLEAN_OK`、`STALE_OLD_CLEAN_COMPILE_FAILED_OK`、`STALE_NORMAL_REBUILD_WITH_AM_OK`、`STALE_FIXED_BEAN_OK`、`STALE_PACKAGE_MAVEN_PASS`（日志 `target/stale-package-maven-secure.out.log`）。
  - `pwsh -NoProfile -File tests/compile-reliability-maven.ps1` → 输出 `COMPILE_RELIABILITY_MAVEN_PASS`（日志 `target/compile-reliability-secure.out.log`）。
- 构建与解包校验：首次 `build.ps1` 因旧 `dist\echo-agent.jar` 被占用失败（`AccessDeniedException`），将原 `dist` 备份移动到 `target/backup-before-0.8.10-secure-20261218-171210/dist-original-locked-0.8.10-secure`、从本轮既有备份恢复 `dist` 后重跑成功（日志 `target/build-0.8.10-secure-2.out.log` 含 `cargo test --locked` **125 passed; 0 failed** 与 `Package created: ...\release\echo-hot-reload-0.8.10.oiplugin`）。解包到 `target/verify-0.8.10-secure` 共 **21** 个文件，除构建后才追加本节的 `VERIFICATION.md` 外仓库 SHA-256 逐项一致（`RESOURCE_MISMATCH=0`）、`dist/plugin.wasm` 与包内一致、版本文本 `version = "0.8.10"`；旧 release 历史 22 件与本轮备份哈希清单对比 `OLD_SAME=22 OLD_CHANGED=2 OLD_MISSING=0`，变化仅限 0.8.10 两件。
- 本轮最终产物：`release/echo-hot-reload-0.8.10.oiplugin` **398,729 B** SHA-256 `d540c6fc325834764fde20d3520a9c4465b3f66903ee6234d5472229f33d8d31`；`release/echo-agent-0.8.10.jar` **17,556 B** SHA-256 `52d08a8faa37adaba3dc956bb5dcf0be0d9bfebfcc8406ef168cca6bc4f8aba3`（与 `dist/echo-agent.jar` 一致）；`dist/plugin.wasm` **775,086 B** SHA-256 `9e5abfc5b45b469e874e5d89927e46d96b8684eed16cb073e8089e2f63b804d3`。

## 0.8.11 预览版：修复 Windows 仅 package 大小写变化被误报为迁包残留（2026-12-18）

- 现场证据（只读）：用户 oaV2 面板报出的 9 组旧/新产物路径逐项去掉包名前缀后完全相同，仅 ASCII 大小写不同；实际磁盘按字面枚举只有新 mixedCase 目录，旧拼写目录不存在独立条目；对实际 class 执行 `javap` 确认 9 个内部名均为新包名；`.echo-agent/repair-backup/*.hex` 中反编译常量池的包路径也是新拼写。根因是 Windows NTFS 不区分大小写，旧拼写的 `Project::exists` 命中的是更新后的同一个 class 文件，修复前把它当成了旧产物残留。
- 代码修复：`src/auto.rs` 新增 `same_artifact_slot(root, a, b)`，对盘符与 UNC 项目根（`:`、`//`、`\\`）按 ASCII 大小写不敏感比较产物槽位；`diagnose_module_in` 检出 `package != path_package` 时，只有新旧 class 不是同一物理槽位且旧产物存在，才报告迁移残留。fast javac 校验、诊断、打包/重定义拦截、修复命令均保留；真正的跨包残留及大小写区分文件系统（如 `/project`）上的大小写差异产物仍报告。
- 回归测试：新增 `windows_case_only_package_paths_share_one_artifact_slot`、`diagnose_windows_case_only_package_change_is_not_stale_artifact`、`diagnose_case_only_package_change_remains_stale_on_case_sensitive_filesystem`；`cargo test --locked` 退出码 **0**，**128 passed; 0 failed**（日志 `target/cargo-test-0.8.11-locked.log`，耗时约 5 秒）。Windows 根用例覆盖 `C:/`、UNC；MockHost 对 Windows 根使用小写路径键，真实 NTFS 的大小写别名由上述只读现场证据核对。
- 文档与版本：`Cargo.toml`、`Cargo.lock`、`plugin.toml`、`settings.schema.json`、`src/lib.rs`、`README.md`、`docs/design.md`、`CHANGELOG.md` 同步 0.8.11；内嵌 Agent 版本由 Cargo 包版本生成。`settings.schema.json` 已重新解析。版本升级后的正式 `build.ps1` 退出码 **0**，日志 `target/build-0.8.11.out.log`，输出 `Package created: ...\release\echo-hot-reload-0.8.11.oiplugin`。
- 产物校验：`release/echo-hot-reload-0.8.11.oiplugin` **395,134 B**，SHA-256 `58913c600428aac3f418664cfbbf3125f6b478222f2fa4449f92fb4d825d692b`；包内 `plugin.toml` 版本 **0.8.11**。解包读取压缩流：`dist/plugin.wasm` **775,303 B**，SHA-256 `3ed11e7fec479cef604991e6a4a885621ad7f38f44fe995fefa9f0c237c680ce`，与仓库 `dist/plugin.wasm` 一致；`dist/echo-agent.jar` **17,556 B**，SHA-256 `0fa1da650b188b87ac483b0e30b867c9643a7264c0cef17acb19a730b3427d47`，与 `dist/echo-agent.jar` 及 `release/echo-agent-0.8.11.jar` 一致。历史 0.8.10 安装包与旧 release 未删除；未 git commit/push。
- 未做/未验证：未修改 `D:\workspace\back\oaV2-server` 的任何源码、target 或 .echo-agent 目录；未启动/重启服务或 OpenIDEA，未安装或切换 active 插件，未清理用户备份。未在真实 0.8.11 IDE 会话中重跑 oaV2 面板；需要重载/安装 0.8.11 后才生效。本节在正式构建后追加，因此压缩包内的 VERIFICATION.md 是追加前版本；包内可执行产物与版本已按上述哈希核验。

## 0.8.12 预览版：class 结构变更检测、自动快速重启与旧 JAR 提示（2026-12-18）

- 背景（只读现场）：oaV2 在 18:11 重新生成仍为 314 条待复核，经核对为运行中的 `oaV2-server-admin.jar` 停留在 16:59 旧包，最新 `CashFlowEngine.effectiveOaPurpose` 与 Mapper `bankType` 仅存在于 `target/classes` 18:03 产物；Echo Agent 处于 `refresh-only` 模式且未收到宿主重定义，插件无法在热更新前识别结构变更，也无法在旧 JAR 启动时提示。此前仅靠重启后重打或手工发现。
- 代码改动：
  - 新增 `src/abi.rs`：纯 Rust 解析 Java class 文件，提取类名/父类/接口/访问标志/结构属性及非合成员字段、方法签名，忽略方法体 `Code`、`BootstrapMethods`、`MethodParameters` 与 synthetic 成员（lambda 方法、`$assertionsDisabled` 等）；`describe_changes` 生成“新增方法/新增字段/方法签名变更/类声明变更”等原因。
  - `src/fast.rs`：新增 `declared_class_rels`，以源码 package 与嵌套/局部/record/enum/@interface 声明推导主类与 `Outer$Inner` 候选 class 路径（跳过注释、字符串、`.class` 字面量）。
  - `src/auto.rs`：编译前捕获候选 class ABI 与待编译资源；编译成功后对比，发现结构变更或 `src/main/resources` 资源变更就跳过热更新：受管服务运行中时调用 `stop_run`，在 app 退出后按 `uses_managed_debug_jar && needs_package` 先 `package` 再自动 `start_run("app")`，否则直接重启；新进程 `RunStarted` 后清除等待标记并提示“自动重启完成”。未跟踪实例但 `.echo-agent/status.json` 显示 JVM 存活时提示手动重启。宿主 `java-classes-redefined` 失败、`debug.reloadChangedClasses` 命令失败、Agent 状态 `restart_required`/`pending_restart` 均走同一自动降级重启，按 `change_seq`/`restarted_seq` 与状态更新时间防止重复停止。启动 app 时比较实际 JAR 与最近成功编译时间，落后则提示旧 JAR 并标记 `jar_stale`。`resync`/项目关闭清理新增临时字段；状态栏与面板忙碌态显示“正在重启服务”。
  - `src/redefined.rs`：`java-classes-redefined` 失败分支先调用 `auto::reload_failed`，成功停止旧服务则通知“已自动重启服务”，否则保留原“类重定义失败”提示与重新编译动作。
- 测试与验证：
  - 新增 `abi` 5 项（方法体变化 ABI 不变、新增方法/字段、签名/修饰符变化、synthetic 忽略、坏字节不 panic）与可选真实 class 解析用例；`fast` 新增 2 项（嵌套/局部/record/enum/@interface 候选，注释字符串与 `.class` 忽略；默认包/不确定 package）。
  - 新增 `auto` 7 项：捕获与结构判定/方法体不误报、资源变更、结构变更跳过宿主重定义并自动重启、Debug fat jar 先重打 JAR 再启动、`reload_failed` 降级、Agent 状态自动重启去重、旧 JAR 提示、宿主重定义失败事件端到端。
  - 真实业务 class 只读验证：`ECHO_ABI_SAMPLE` 指向 oaV2 当前 `CashFlowEngine.class` 与 `CashFlowRows$PaymentFormRow.class`，输出 `REAL_CLASS_OK org/dromara/oaV2/biz/cashflow/support/CashFlowEngine 39`、`REAL_CLASS_OK org/dromara/oaV2/domain/cashflow/model/CashFlowRows$PaymentFormRow 33`。
  - 正式构建 `target/build-0.8.12.out.log`：`cargo test --locked --lib` **144 passed; 0 failed**；`cargo test --locked`（含 0 doctest）全部通过；release wasm 编译成功；`Package created: ...\release\echo-hot-reload-0.8.12.oiplugin`，退出码 0。
- 产物校验：`release/echo-hot-reload-0.8.12.oiplugin` **414,164 B**，SHA-256 `25230cba87c7df4e7377082fbe67d9dbe8ab9ad28b2ab652ac051684f230d1d3`，包内 `plugin.toml` 版本 **0.8.12**；包内 `dist/plugin.wasm` **825,470 B**，SHA-256 `365cdbd5a8ffe5020d91b93080241775955f6a8671ff3ce121c0deab58ed9fdf`（与仓库 `dist/plugin.wasm` 一致）；`dist/echo-agent.jar` 与 `release/echo-agent-0.8.12.jar` 均 **17,322 B**，SHA-256 `15a404d1a2ccf07484244649b6ef7e50eb841108f2ae543a3d825c2cf22efc09`。历史 0.8.11 两件哈希未变（`58913c60…` / `0fa1da65…`）。
- 未做/未验证：未在真实 OpenIDEA 会话安装 0.8.12 或做 GUI 实拍/端到端点击；未修改/部署 `D:\workspace\back\oaV2-server`，未启动或重启 OA 服务；未执行数据库写操作、未 commit/push。需要用户安装 0.8.12 插件包并重载/重启 OpenIDEA 后，对真实工程验证结构变更自动重启与旧 JAR 提示；0.8.12 为预览构建，未签名。

## 0.11.0 预览版：性能专项（2026-12-21）

- 改动前备份：`target/backup-before-0.11.0-20261221-141823`（含改动前 `src`、`agent/src/main`、`docs`、`plugin.toml`、`Cargo.toml/lock`、`settings.schema.json`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`build.ps1`、`dist`、`release` 与 `release-hashes-before.txt`）。首次 `build.ps1` 因旧 `dist\echo-agent.jar` 被占用失败（`AccessDeniedException`），按既有做法将原 `dist` 移入备份 `dist-original-locked-0.11.0` 并从备份 `dist` 恢复后重跑成功；未提交、未推送、未安装/重启 OpenIDEA、未修改用户项目/IDE/数据库，未触碰 `tests/` 与 `target/bench011`。
- SDK/WIT 核查（只读）：`vendor/openidea-plugin/wit/events.wit` 第 19-20 行事件仅为 `file-opened(string)`、`file-saved(string)`，`types.rs` 第 506-517 行 `DocumentChanged` 只有 `path/project/base_version/version/changes`，第 587-595 行 `FilesChanged` 只有 `project/generation/created/modified/removed`；没有手动保存/自动保存来源字段，因此无法区分主动保存，统一对自动内容变更实施 1200ms 末次防抖，手动「编译更新」命令立即执行。
- 实现（关键行号）：
  - `src/auto.rs` 第 11 行 `IDLE_MS=1_200`；第 396 行 `debounce_timer_id`；第 1679-1702 行 `timing_text`/`record_redefined_event`；第 1696 行起记录交接耗时；第 1744/1779 行状态文案改为等待 1.2 秒；第 1795 行 tooltip 分段时间。
  - `src/auto.rs` 第 487-543 行 `analyze_changes` 改用编译在途资源快照并在结构/资源分类中识别 MyBatis `<mapper>` XML；第 646 行仅在 `debug` + 新版 `refresh-only` Agent 就绪 + 仅 Mapper XML 变化时跳过热更新与自动重启，提示手动「刷新 Spring（当前 Agent）」，不自动写刷新请求、不假报已生效；非 debug/非 Mapper/结构变化保持原自动重启规则。
  - `src/auto.rs` 第 2130 行起 `start()` 捕获 `last_change_to_compile_ms` 并把 `pending`/`pending_resources` 移入在途快照；`process_exited` 编译成功保留编译期间新改动、失败时把在途快照并回待编译集合并清 `inflight_active`；`schedule_auto_compile`/`maybe_auto_compile`（第 2178-2195 行）用宿主 `schedule` 定时器替代原 5 秒 `sleep`/编辑器轮询；`handle_timer`（第 2814 行起）按项目 id 与窗口归属处理重定义/防抖定时器，重定义交接记录 `last_handoff_at`；`resync`/`project_closed`/`reset` 清理在途字段，保持多项目隔离与手动重试。
  - `src/redefined.rs` 第 92/239 行解析 Agent 刷新耗时，第 248 行 `refresh_only_agent_ready`（只读 status.json，不自动授权），第 416/458 行记录 `java-classes-redefined` 事件到达耗时，第 762-765 行在重载记录展示插件分段时间与 Agent 刷新耗时。
  - `agent/src/main/java/dev/echo/agent/EchoAgent.java` 第 39 行新增耗时字段，第 144-157 行计时刷新请求，第 609-656 行分别计时 Spring 刷新与 MyBatis XML 重载，第 321/356 行在 `status.json` 输出 `refresh_ms`/`spring_ms`/`xml_ms`（仅数值，不含业务内容）；未改 `MyBatisXmlReloader` 重载逻辑。
  - 版本/文档：`Cargo.toml`/`Cargo.lock`/`plugin.toml`/`settings.schema.json`/`src/lib.rs` 同步 0.11.0；`README.md`、`CHANGELOG.md`、`docs/design.md` 记录 1200ms 防抖、编译中改动保留、Mapper XML 手动刷新分流、分段时间字段与限制。
- 自动化验证（实际执行）：
  - `cargo test --locked`：**150 passed; 0 failed**（0 doctest；日志 `target/cargo-test-0.11.0-final.log`）。新增/更新覆盖：1200ms 末次防抖定时器、同内容保存回声不重置且不重复入队、手动编译立即执行、Maven 编译中保存的改动保留并合并一次后续编译、编译失败恢复在途待编译文件、debug Mapper XML 分流且不自动写刷新请求、交接到重定义事件耗时记录；既有事件序列/失败重试/多项目/旧功能 141+ 项回归通过。
  - `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\build.ps1`（PATH 含 cargo 与 JDK 17）：退出码 0，`cargo test --locked` **150 passed; 0 failed**，release wasm 编译完成，`Package created: ...\release\echo-hot-reload-0.11.0.oiplugin`（日志 `target/build-0.11.0-final.out.log`）。
  - Java Agent 独立可靠性测试（编译 `agent/src/main` + 既有 `agent/src/test` 到 `target/agent-test-0.11.0`，`-Decho.test.dir=target/echo-agent-it-0.11.0-final`）：输出 `EchoAgentReliabilityTest: 2 scenarios passed`；`status.json` 已包含 `refresh_ms`/`spring_ms`/`xml_ms` 字段。
  - 解包与旧包校验：解包 `release/echo-hot-reload-0.11.0.oiplugin` 到 `target/verify-0.11.0` 共 **21** 个文件，除构建后追加的本节 `VERIFICATION.md` 外仓库文件 SHA-256 逐项一致（`RESOURCE_MISMATCH=0`），包内 `plugin.toml` 版本 `0.11.0`；旧 `release` 44 件与备份哈希清单对比 `OLD_SAME=44 OLD_CHANGED=0 OLD_MISSING=0`，仅新增 0.11.0 两件；`release/echo-hot-reload-0.10.4.oiplugin` SHA-256 `570079e79a8896862b5ad006812f3fd913746f7c35826d581e6208b4ada1beff`、`release/echo-agent-0.10.4.jar` SHA-256 `88dbbedf527f8a303783c511da34927fdb069e7d0e1cd6ec92f7af2242f01c54` 保持不变。
- 最终产物（重打包后）：`release/echo-hot-reload-0.11.0.oiplugin` **434,027 B** SHA-256 `dbcea822428a7e458290d3cc828049a615d056731637dadef044aef31cd9c496`；`release/echo-agent-0.11.0.jar` 与 `dist/echo-agent.jar` 均 **22,842 B** SHA-256 `fe39cf8c5b2258d0d9216ddcf4f530d7e8da92418cf866957360c204814bea50`；`dist/plugin.wasm` **840,395 B** SHA-256 `f57d62da2d06b2f94de73d0b4ee6cfa3e328e3add19f47e2f97e0c37a2d9e0a1`。包内 `VERIFICATION.md` 为追加本节与最终哈希前的版本。
- 未验证/限制：未在真实 OpenIDEA 会话安装 0.11.0 或做 GUI 实拍/真实项目端到端联调；未修改或启动用户项目/OA/IDE 服务，未操作数据库，未 commit/push；`MyBatisXmlReloader` 首次刷新曾只记录 XML mtime 基线、第二次刷新才按变化重载（已在同版本纠偏中修复，见下节），Mapper 分流以 `debug` + 新版 `refresh-only` Agent 状态文件与 `<mapper>` XML 特征为条件，不探测 MyBatis 内部加载列表，首次手动刷新可能只建立基线，需按提示再刷新或重启确认；分段时间链路仅由 MockHost/Agent 独立测试验证字段与计算，未在真实宿主测得端到端毫秒值，也未与独立任务的 `tests/`/`target/bench011` 联动。插件包未签名。

## 0.11.0 预览版：MyBatis XML 刷新纠偏（2026-12-21）

- 改动前备份：`target/backup-before-0.11.0-fix-20261221-142615`（含旧 `target/bench011` 结果、`src/auto.rs`、`src/redefined.rs`、`README.md`、`CHANGELOG.md`、`VERIFICATION.md`、`tests/bench011/run-bench011.ps1`；首次 `build.ps1` 因旧 `dist/echo-agent.jar` 被占用报 `AccessDeniedException`，将原 `dist` 移入备份 `dist-original-locked-0.11.0-correction` 后重建 `dist` 重跑成功）；未提交、未推送、未安装/重启 OpenIDEA、未修改用户项目/IDE/数据库。
- 实现（关键行号）：
  - `agent/src/main/java/dev/echo/agent/EchoAgent.java` 第 642-668 行 `SpringRefresher.refresh` 汇总 MyBatis 结果，失败/不支持分别回执 `refresh_failed`/`restart_required`；第 768-1155 行 `MyBatisXmlReloader` 改为按每个 `Configuration` 的内容哈希判断变化（首次刷新见到资源即重载，不再只记 mtime），支持标准 MyBatis-Spring `file [绝对路径]` 与 `file:` URL；解析前安全预检无效 XML 与 `cache`/`cache-ref` 复杂映射；按 Mapper 资源归属清理旧 `MappedStatement` 并重建 StrictMap 短名别名（保留其他 namespace 同名 id）；解析异常快照回滚保留旧 SQL 并可重试；jar/classpath 资源显式计入 `restart_required`。
  - `src/redefined.rs` 第 108-145、657-660 行新增 `FeedbackKind::RestartRequired` 与 `restart_required` 回执渲染，面板显示「需要重启服务」；第 915-921 行新增对应测试断言。
  - `src/auto.rs` 第 646-654 行 Mapper XML 分流提示更新为首次刷新直接重载、说明 jar/复杂映射会回执需要重启；第 5125 行测试同步断言「首次刷新」「需要重启服务」。
  - `tests/bench011`：新增 `BenchUrlMapper` 与模板；`BenchConfig` 第 36 行通过 MyBatis-Spring `FileSystemResource` 加载主 Mapper（`file [绝对路径]`），`mybatis-config.xml` 以 `file:` URL 加载第二个 Mapper；`BenchController` 第 53/83/89 行暴露两类查询值与 SQL；`run-bench011.ps1` 验证两类资源形式、首次修改、3 轮同时修改、无效 XML 保留旧查询与恢复，并生成 `target/bench011/report.md`（不含本机路径）、`summary.md`、`result.json`。
  - 文档：`README.md` 第 37/62/97 行、`CHANGELOG.md` 第 9-10 行、`tests/bench011/README.md` 同步纠偏说明，移除旧的首次 mtime 基线限制提示。
- 自动化验证（实际执行）：
  - `cargo test --locked`：**150 passed; 0 failed**（0 doctest；日志 `target/cargo-test-0.11.0-correction.log`）。
  - `powershell.exe -NoProfile -ExecutionPolicy Bypass -Command '$ProgressPreference="SilentlyContinue"; & ".\build.ps1"'`：退出码 0，`cargo test --locked` **150 passed; 0 failed**，release wasm 构建完成，`Package created: ...\release\echo-hot-reload-0.11.0.oiplugin`（日志 `target/build-0.11.0-correction.out.log`）。
  - Java Agent 可靠性测试（`-Decho.test.dir=target/echo-agent-it-0.11.0-correction`）：`EchoAgentReliabilityTest: 2 scenarios passed`。
  - MyBatis 反射探针（临时目录 `target/mybatis-fix-test`）：输出 `SAME_SHORT_ID_OK`、`INVALID_KEEPS_OLD_AND_RETRY_OK`、`COMPLEX_RESTART_REQUIRED_OK`、`JAR_RESOURCE_RESTART_REQUIRED_OK`，验证同名短 id 其他 namespace 保留、无效 XML 保留旧 SQL 可重试、cache 复杂映射与 classpath/jar 资源显式 `restart_required`。
  - 最终包内 `dist/echo-agent.jar` 基准（`-Rounds 3`）：`status=passed`，`result.json` 中 15 项 `assertions` 全部 `true`、`product_defects=0`；首次 XML 修改 `first_change_reloaded=true`（两类路径同时重载）；3 轮 `file [绝对路径]` 与 `file:` URL 查询值依次 `XML_PROBE→XML_R1→XML_R2→XML_R3` / `XML_PROBE→URL_R1→URL_R2→URL_R3`，PID/SqlSessionFactory/Configuration 身份不变；无效 XML 回执 `refresh_failed` 且保留旧查询，恢复有效 XML 后回执 `refreshed` 返回 `XML_RECOVERED`；`cleanup` 中 JDI 与 Java 主进程均退出；`target/bench011/report.md` 本机路径扫描 0 命中。
  - 解包校验：`release/echo-hot-reload-0.11.0.oiplugin` 解包到 `target/verify-0.11.0-correction` 共 **21** 个文件，除打包后追加的本节外与仓库 SHA-256 逐项一致（`checked=21 mismatch_count=0`），包内 `plugin.toml` 版本 `0.11.0`；旧 0.10.4 两件 SHA-256 保持不变（`88dbbedf527f8a303783c511da34927fdb069e7d0e1cd6ec92f7af2242f01c54` / `570079e79a8896862b5ad006812f3fd913746f7c35826d581e6208b4ada1beff`）。
- 最终产物哈希：
  - `release/echo-agent-0.11.0.jar` 与 `dist/echo-agent.jar`：**30,233 B**，SHA-256 `b54884e638124192c40deca90583f58bb504f2e07ef1eca41bf6315a2d03c9f1`；
  - `release/echo-hot-reload-0.11.0.oiplugin`：**451,371 B**，SHA-256 `7ebe7a148839398fa38299f67cfa2ceddc256bd5a8cde74c4c2b64d9dd8e0077`；
  - `dist/plugin.wasm`：**848,193 B**，SHA-256 `34017457162b91a187bdb9379188fba5af35e63448d25bad4971e84b66802cc4`。
  - 注：本段在最终打包后追加，包内 `VERIFICATION.md` 为追加本段前的版本，其余文件一致。
- 未验证/限制：未在真实 OpenIDEA 会话安装 0.11.0 或做 GUI/真实项目端到端联调；未修改/启动用户项目、IDE、服务或数据库，未 commit/push；MyBatis XML 热重载仅覆盖本机文件形式的 Mapper XML，jar 内/classpath XML 与含 `cache`/`cache-ref` 的复杂映射回执 `restart_required` 并在面板提示需要重启，未实际执行重启流程；纯 XML 解析耗时未单独测量；未验证多个 `SqlSessionFactory` 共享同一资源或高并发查询下的刷新竞态；插件包未签名。

## 0.11.1 预览版：refresh-only 无修改刷新误停服务修复（2026-12-21）

- 改动前备份：`target/backup-before-0.11.1-20261221-154056`（含 `src`、`agent/src`、`tests`、`docs`、版本配置、`dist`、全部 `release` 与 `release-hashes-before.txt`；未提交、未推送、未部署、未安装/重启 OpenIDEA、未修改用户项目/IDE/服务、未操作数据库）。现场发现本仓库文件在任务执行期间被外部进程从 0.11.0 改为 0.12.0 并新增 `release/echo-agent-0.12.0.jar`、`release/echo-hot-reload-0.12.0.oiplugin`；本轮按任务单输出 0.11.1，将版本配置同步为 0.11.1，0.12.0 两件按既有改动/旧包原样保留未删除（旧包哈希对比 `OLD_SAME=48 OLD_CHANGED=0 OLD_MISSING=0`）。
- 现场只读核实：`D:/workspace/AITravel/Back/.echo-agent/status.json` 中 `pid=35448` 进程不存在、`state=stopped`、`pending_restart=true`、`pending_failures=1`；`failures.spring` 显示 17 份 `URL [jar:file:/...yudao-server.jar!/BOOT-INF/lib/...!/mapper/...xml]` 被旧 Agent 报 `resource is not a local file ... restart required`，触发插件 `handle_agent_status` 自动 `stop_run`。真实根因是 refresh-only/MyBatis XML 回执被当作 Java 结构变更自动停服，且旧 Agent 将不可热更 jar XML 存在本身视为修改/重启项。
- 实现（关键行号）：
  - `agent/src/main/java/dev/echo/agent/EchoAgent.java` 第 662-668 行汇总：`restart required` 明确需手动重启且不自动停服，`skipped` 单列并提示 jar/classpath 存在不等于修改、不计为 reloaded；第 822-833 行对 `jar:`/`classpath:`/`zip:`/`URL [jar:...]`/`!/` 等非本地资源只计 `skipped`，不再计入 `restart_required`；第 1131/1172 行 `resolveFileResource`/`isNonLocalResource` 统一识别非本地资源。仅 skipped 且无实际刷新时状态仍为 `refresh_skipped`，不报成功；本地文件资源仍按内容哈希重载，no-op 保留已加载 SQL，混合资源可只刷新本地。
  - `src/auto.rs` 第 648 行更新 Mapper XML 手动刷新提示（jar/classpath skipped、复杂 XML 提示手动重启且不自动停服）；第 755-766 行 `handle_agent_status` 对 `mode=refresh-only`、`class=spring` 或带 `request_target/request_seq` 的刷新回执直接忽略，不调用 `stop_run`，覆盖旧 Agent 残留 pending、17 份 jar XML 误报、复杂 XML 与失败；reload 模式真正 Java 结构变化仍自动重启。第 4971、5210 行新增 Rust 回归。
  - `src/redefined.rs` 第 248-260 行 `refresh_only_agent_ready` 不再因旧 `pending_restart`/失败拒绝把 Mapper XML 修改路由到手动刷新；第 656 行 `restart_required` 面板提示「请手动重启，不自动停服」；第 917、1163 行测试更新。
  - `tests/refresh-only-jar.ps1`（第 119-187 行）与 `tests/fixtures/mybatis/` 新增真实临时 jar 17 份 Mapper XML + 真实 MyBatis + 真实 Echo Agent refresh-only 子进程回归；`tests/bench011/run-bench011.ps1` 默认 Agent 更新为 0.11.1。版本/文档同步 `Cargo.toml`、`Cargo.lock`、`plugin.toml`、`settings.schema.json`、`src/lib.rs`、`README.md`、`CHANGELOG.md`、`docs/design.md`、`tests/bench011/README.md`。
- 验证命令与实际结果：
  - Java Agent 可靠性测试（`target/agent-test-0.11.1/classes`，JDK 17 运行）：`EchoAgentReliabilityTest: 2 scenarios passed`。
  - `cargo test --locked`（PATH 含 `C:\Users\admin\.cargo\bin`）：**153 passed; 0 failed**（0 doctest；日志 `target/cargo-test-0.11.1.log`）。
  - `pwsh -NoProfile -File tests/refresh-only-jar.ps1 -Jar release/echo-agent-0.11.1.jar -OutputDir target/refresh-only-jar-0.11.1`：退出码 0，输出 `JAR17_NOOP_REPEAT_SAME_PID_NO_PENDING_OK`、`JAR17_MIXED_LOCAL_REFRESH_PRESERVES_LOADED_SQL_OK`、`JAR17_COMPLEX_XML_MANUAL_RESTART_PROMPT_OLD_SQL_KEPT_OK`、`REFRESH_ONLY_JAR_PASS`（日志 `target/refresh-only-jar-0.11.1.out.log`）；验证 17 份 jar 资源反复刷新同 PID、`pending_restart=false`、no-op SQL 保留、混合本地刷新与复杂 XML 手动重启提示且旧 SQL 保留。
  - `pwsh -NoProfile -File tests/bench011/run-bench011.ps1 -Jar release/echo-agent-0.11.1.jar -Rounds 3 -OutputDir target/bench011-0.11.1`：退出码 0，`BENCH011_STATUS=passed`，`result.json` 15 项 assertions 全为 true、`product_defects=0`、3 轮 XML 均 `passed/refreshed`，`cleanup.app_exited=true`、`cleanup.jdi_driver_exited=true`（日志 `target/bench011-0.11.1.out.log`）。
  - `powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\build.ps1`（PATH 含 cargo 与 JDK 17；首次因旧 `dist\echo-agent.jar` 被占用报 `AccessDeniedException`，按既有做法将旧 `dist` 移入备份并用备份恢复后重跑）：退出码 0，`cargo test --locked` **153 passed; 0 failed**，输出 `Package created: ...\release\echo-hot-reload-0.11.1.oiplugin`（日志 `target/build-0.11.1.out.log`）。
  - 解包核对：`release/echo-hot-reload-0.11.1.oiplugin` 解包到 `target/verify-0.11.1` 共 **21** 个文件，除构建后追加的本节 `VERIFICATION.md` 外与仓库 SHA-256 逐项一致（`mismatch_count=0`），包内 `plugin.toml` 版本 `0.11.1`；旧 `release` 文件与备份清单对比 `OLD_SAME=48 OLD_CHANGED=0 OLD_MISSING=0`，仅新增 0.11.1 两件。
- 最终产物哈希：
  - `release/echo-agent-0.11.1.jar` 与 `dist/echo-agent.jar`：**30,567 B**，SHA-256 `cf58b87c1528816ea73dac86a72115f2479e66d19daacda544e103ca0d2de433`；
  - `release/echo-hot-reload-0.11.1.oiplugin`：**454,995 B**，SHA-256 `b026044b57382bf9ab7aa7ee36f58e0afd581a7af04029f7f37a974cc06e7a11`；
  - `dist/plugin.wasm`：**849,104 B**，SHA-256 `1b33a0ac30ff35fe01592461871b66cc1ed0ce06ad93079db411979504e1a7b4`。
- 只读定位（未改代码）：`-cp` 启动现有实现为 `launch=java` 直接追加用户 `java_args`（`src/lib.rs` 第 930-945 行）、手动初始化默认 `-cp target/classes <主类>`（`src/lib.rs` 第 1155 行）、HotSwap 用 `-cp` 拼模块输出（`src/hotswap.rs` 第 66 行）；启动路径不会自动把 Maven 依赖清单注入 `-cp`（命令行长度限制见 `src/lib.rs` 第 446-449 行）。本地依赖清单生成条件在 `src/fast.rs` 第 333-496 行：仅 fast javac 需要时对 `c.pom` 所在 reactor 模块执行 `mvn -q dependency:build-classpath -Dmdep.outputFile=target/echo-cp.txt`（先 `-o` 离线，失败再去掉 `-o` 联网重试；子模块需 `-pl <module> -am`），要求模块在 reactor、Maven 与本地 `~/.m2`/仓库可用；兄弟模块 `target/classes` 手动排在外部 jar 前，清单缓存在插件 storage，不改变运行服务 `-cp` 参数。
- 未验证/限制：未在真实 OpenIDEA 会话安装 0.11.1 或做 GUI/真实项目端到端联调；未修改/启动用户项目、IDE、服务或数据库，未 commit/push；`tests/refresh-only-jar.ps1` 使用测试桩 `LiveBeansView` 触发 Agent 真实 MyBatisXmlReloader 调用，未使用完整 Spring Boot 容器（完整 Spring Boot/MyBatis/H2 回归由 bench011 覆盖）；未验证多个 `SqlSessionFactory` 共享同一资源或高并发刷新竞态；插件包未签名。包内 `VERIFICATION.md` 为本节追加前版本。
