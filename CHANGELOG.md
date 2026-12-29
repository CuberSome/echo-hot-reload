# 更新日志

## 0.21.1 审查修复（2026-12-23）

- **修复 CGLIB 代理 Controller 路由刷新与异常吞错**：`refreshControllerMappings` 改用 `target.isAssignableFrom(beanType)` + `beanName` 匹配代理子类，注销前保留原映射快照，重扫描失败时尝试回滚原映射、输出 `stderr` 日志并在回执中显式返回 `route refresh failed`。
- **收紧 `is_jbr_java` 识别**：存在 `release` 文件时严格以文件内容为准，仅在不可读时回退路径匹配；补充单测防普通 JDK 误判。

## 0.21.0 JBR 增强热更与路由刷新（2026-12-23）

- **自动识别 JBR / DCEVM 增强热更**：`is_jbr_java` 识别 JetBrains Runtime（路径或 `release` 文件含 `JetBrains`/`JBR-`/`dcevm`），在 `echo`/`debug` 引擎下自动注入 `-XX:+AllowEnhancedClassRedefinition`（普通 JDK 不注入、零启动风险），并在面板引擎栏显示 `JBR 增强热更` 标识。
- **Controller 路由轻量热刷新**：`SpringRefresher.FrameworkCacheRefresher.refreshControllerMappings` 在 `@RestController`/`@Controller` 类重定义后，仅针对该目标类安全注销旧 `RequestMappingInfo` 并重新调用 `detectHandlerMethods(beanName)`，回执透出 `routes refreshed`。

## 0.20.1 细节收口（2026-12-23）

- **启动预热纯内存空编译**：`EchoCompiler.warmupFromArgfile` 在建立 `StandardJavaFileManager` 与注解处理器类加载器缓存后，复用 `IsolatedWarmupFileManager` + `WarmupSource` 执行一次纯内存空编译（剥离 `-d`/`-s` 参数，不读用户源码、不写磁盘），把首次 Java 修改时的 `javac` / Lombok 初始化开销前移到服务启动阶段。
- **单类热更新回执摘要透出**：`EchoAgent.reportBatch` 单类 `reloaded` 时保留 `outcomes.get(0).message`，透出 `Controller updated`、`MP entity updated`、`Jackson cache flushed` 等框架刷新提示。

## 0.20.0 完整体验收口（2026-12-23）

- **冷启动首次修改预热**：`process_started` 检测到 `app` 服务启动（`echo` / `debug` 引擎）时，立即在后台调用 `prewarm_resident_compiler`（附带已有 `--warmup-argfile`），把首次 Java 修改的常驻编译器与类加载器初始化成本前移到服务启动期间。
- **结构变更闭环与精确原因**：`EchoAgent` 将 JVM `UnsupportedOperationException` 归类为简短中文标签（`加/删方法`、`改方法签名`、`加/删字段`、`改修饰符/注解`、`类层级变化`）；面板仅在 `RestartRequired` 时展示显式「重启服务」按钮（需手动点击，绝不自动停服）。
- **轻量框架缓存刷新（纯反射、零新依赖）**：新增 `FrameworkCacheRefresher`，在 Java 类重定义成功及手动 Spring 刷新后自动清理 Spring 容器内 `ObjectMapper` 的 Jackson 序列化/反序列化缓存，并识别被重定义的 `@RestController`/`@Controller` 与 MyBatis-Plus `@TableName` 实体给出简短状态提示。
- **工程收口**：同步 `Cargo.toml`、`plugin.toml`、`README.md` 与单测版本至 `0.20.0`；激活时统计插件数据目录多余的历史 `echo-agent-*.jar` 并记录清理提示（因 OpenIDEA Plugin SDK 未提供文件删除接口，不强制删除）。

## 0.19.3 性能优化（2026-12-23）

- **消除空闲后与 Metadata GC 抖动（P0）**：`EchoCompiler` 在同一组编译参数与 classpath 下缓存注解处理器 `URLClassLoader` 及处理器 `Class<?>`（仅扫描含 `META-INF/services/javax.annotation.processing.Processor` 的条目一次），每轮仍重新实例化处理器以隔离状态，避免重复创建 386 条目类加载器与 Lombok `ShadowClassLoader` 解包，彻底消除每 ~7 轮触发的 `Pause Full (Metadata GC Threshold)`；显式传入 `-proc:none` / `-proc:only` / `-processor` / `-processorpath` / `--processor-path` 时回退原生处理器发现。
- **加速首次修改（P0）**：`prewarm` 在 `.echo-agent/javac.argfile` 已存在时向常驻编译器传入可选 `--warmup-argfile`，在防抖等待窗口内提前建立 `StandardJavaFileManager` 与注解处理器类加载器缓存（不读取用户源码、不写入磁盘、不运行额外虚拟编译），首轮编译直接命中复用缓存。
- **降低常驻编译器内存上限（P1）**：常驻 javac `-Xmx` 从 `512m` 调整为 `320m`；参数/classpath 变化或退出时同步关闭 `cachedApLoader`，`canonicalPathCache` 超过 4096 条目自动清理，防止长期运行内存膨胀。

## 0.18.1 紧急修复（2026-12-23）

- 常驻 javac 目录修复：`fast::prepare` 写出的 `@argfile` 改用规范化绝对 `-d` 目标目录、源码绝对路径，并对含空格/引号/反斜杠的 classpath 与路径逐项引用；`compiler::submit` 启动常驻 javac 时向 `host::start` 传入对应项目 `Some(p)` 而非默认插件数据目录，避免相对 `-d` 把新 class 写到错误位置、项目只剩旧 class。原快速编译与后台 javac 回退路径保持兼容。
- 产物更新校验：准备编译前只针对本次目标 class 记录存在性、修改时间（秒）基线，并仅在时间戳缺失或等于当前秒时读取内容指纹；javac 退出 0 后除存在性外，时间戳推进直接视为更新，同秒或缺失时间戳时内容确实变化也视为更新（同秒同长度内容变化正确通过、内容未变拒绝），无时间且无更新证据不误报成功；相同字节重写但时间戳推进仍按成功处理。无基线条目保留原存在性兼容。常驻 javac 未通过时沿用原有单次 Maven 回退，Maven 退出后同样核对基线，仍未更新则标记失败、保留待编译改动且不交接宿主热重定义。
- 回归与验证：Rust 单测补充不同 cwd/绝对 `-d`、Windows 混合大小写与空格引用、预存旧 class 未更新拒绝、相同字节重写更新成功、javac 与 Maven 未更新时不误交接；`tests/perf018.ps1` 增加独立 JDK17 在含空格绝对路径、不同工作目录下真实编译，核对目标 class 更新时间与 cwd 无越界误写；`cargo test --locked` 与 `build.ps1` 重建并生成 `dist`、`release/echo-hot-reload-0.18.1.oiplugin`、`release/echo-agent-0.18.1.jar`（保留历史产物）。

## 0.18.0 性能 P0/P1（2026-12-23）

- 事件调度：单个不同文件的 `FilesChanged` 改为 300ms 目标防抖（宿主定时器 250ms 下限之上），保留文档 800ms、保存目标 100ms（宿主 250ms 下限）、批量 1200ms、同路径去重、暂停不入队、编译中改动合并与 64 个不同文件上限；跨事件连续到达的单个不同文件在已有待编译文件时升级为批量 1200ms 合并，避免按 300ms 拆成编译风暴。
- Mapper XML 直接同步：标准无过滤模块的本地 MyBatis Mapper XML 允许 MyBatis 动态变量（如 `${sortingField.order}`）在已有输出中按相同源/目标占位符序列原样存在，写入 target 的 SQL 内容逐字不变；已展开、源/目标占位符序列不一致、缺失/非法占位符、Maven 构建变量、`@...@`、不安全路径、POM `filtering/resources/targetPath` 与缺失/删除仍一律回退 Maven。
- 常驻增量 javac：新增 `src/compiler.rs` 与随内置 Agent JAR 打包的 `dev.echo.agent.EchoCompiler`（`--release 8`、`ToolProvider.getSystemJavaCompiler().run` 读取已有 javac `@argfile`、保留注解处理，不在业务 JVM 编译）；每项目用项目独立 JDK 的 `java` 经本地 SDK `host::Child::start` 与 stdin/stdout 序号行协议驱动，分块行缓冲、请求/结果序号匹配，不开放网络、不监听项目指令文件。编译完成复用原有产物校验与成功/失败回退，编译失败不报成功且只回退一次不循环；进程不可用、退出、超时或 Agent JAR 缺少入口时明确回退原后台 javac，项目关闭、配置/POM/依赖变化、停用与闲置 60 秒释放进程。
- Agent reload 加速：`EchoAgent` reload 模式改用 `WatchService` 递归监听 class 输出目录，定向处理已变更 class（含内部类）、动态注册新目录，仅保留 5 秒低频全量兜底扫描；监听不可用或事件溢出时回退原目录扫描，刷新请求仍独立 100ms 轮询且不覆盖回执，重名冲突继续明确 `restart_required`，失败不中断循环、不自动停服。
- 回归与验证：补充 Rust 单测覆盖单文件 300ms/批量 1200ms/跨事件合并、Mapper XML 动态变量与拒绝矩阵、常驻 javac 协议/回退/项目关闭与闲置释放；新增 `tests/perf018.ps1` 用独立 JDK17 实测常驻 javac 冷热多轮、注解处理、真实编译失败与修正恢复，以及真实 Agent 同 PID 方法/内部类替换、独立刷新回执、新目录发现与重名冲突保护；报告保存 `target/perf018`。版本号同步 0.18.0，重新生成 `dist` 与 `release/echo-hot-reload-0.18.0.oiplugin`、`release/echo-agent-0.18.0.jar`（保留全部历史产物）。
- 收尾纠偏：POM/配置变化不再直接丢弃在途常驻 javac 会话，改为在途请求正常结束后释放旧进程（空闲立即释放），项目关闭/停用/重置/插件停用仍立即释放；定时器触发但会话缺失时按现有不可用路径回退原后台 javac，不遗留忙态；初轮/后续轮询或空闲定时器调度失败均终止 worker 并明确回退，清理 poll_session 重复判断；补充端到端 MockHost 子进程结果走 process_exited 成功不启动 Maven、后续可编译及失败回退后恢复测试。

## 0.17.0 性能专项（2026-12-23）

- 纯资源直接同步：自动编译检测到仅资源改动且不超过 64 件、全部为启用模块 `src/main/resources`（等配置资源目录）对应的本地 MyBatis Mapper XML 或 yaml/yml 时，直接按模块相对路径写入 `target/classes`，不启动 Maven；越界路径、`${...}`/`@...@` 占位符、POM 声明 filtering/resources/targetPath、缺失/删除、Mapper 与 YAML 混合、含 Java 混改或超过上限等情况一律回退原有 Maven 流程。YAML 仅提示「已同步，待手动重启生效」，绝不停服。
- Mapper 刷新覆盖两种引擎：Debug 与内置 Echo（Agent `mode=reload` 与 `refresh-only`）均重新启用现有 target+seq 刷新协议；Agent reload 模式同时轮询刷新请求、启动时忽略历史残留请求，并保留原有 Java 类重定义能力、MyBatis XML 冲突回滚/复杂特性保护与失败提示。reload 模式刷新回执不会被后续类扫描状态覆盖。
- Java 单模块增量提速：`fast::prepare` 缓存按配置 + `deps.cp` 内容生成的 classpath 与编译 release，配置保存、POM 事件、依赖重新生成、重置与项目关闭时失效，避免热路径重复生成 classpath/读取 POM；内置 Echo 启动配置补齐后台 `deps` 运行项，Debug/Echo 共用 Exploded 依赖缓存与 `javac` 配置；短进程 javac 增加低启动开销 JVM 参数（不关闭注解处理，不把编译器塞进业务 JVM）。
- 状态栏区分「同步完成」与「编译完成」，仅把匹配 target+seq 且真实重载 Mapper 的回执显示为「已生效」；记录变更到编译/同步耗时、变更到匹配回执总耗时，旧回执、未重载、YAML 同步与未启动 Maven 不再误报编译或生效。
- 回归覆盖两引擎、文件安全、错误恢复、缓存失效与计时；新增 `tests/perf017.ps1` 真实 reload 模式与 javac 优化前后多轮对比脚本；版本号同步 0.17.0，重新生成 `dist` 与 `release/echo-hot-reload-0.17.0.oiplugin`、`release/echo-agent-0.17.0.jar`（保留全部历史产物）。
- 二次纠偏：无过滤规则标准模块的 YAML 仅含 Spring 运行时变量时，要求源与已有输出占位符序列完全一致（如 `${spring.application.name}`、`${yudao.info.version}`，普通值可不同），仍拒绝 Maven 构建变量与自定义 `@...@`；根/启动/模块（含嵌套中间父 POM）检查 filtering/resources/targetPath，必需 POM 缺失、占位符不一致或已展开一律回退 Maven，并补充真实形状回归。运行中状态栏同步显示精简的同步/编译耗时、匹配回执的实际生效总耗时与 YAML 待重启；内置 Echo Java `reloaded` 回执仅在无待处理失败/重启且时间匹配本次变更/编译时显示已生效，旧回执或无法关联仅显示编译结果，编译失败不被运行中状态遮盖。
- 性能最终纠偏：修复内置 reload 模式刷新请求轮询与 500ms 类扫描绑定导致 XML 刷新平均约 434ms 的问题；单线程改用 `System.nanoTime` 分别调度，刷新请求（含 refresh-only 模式）约 100ms 轮询一次，类扫描在每次扫描完成后至少间隔 500ms 且频率不高于原值，无忙等、单次异常不中断循环，不增加线程、网络或全量扫描；版本保持 0.17.0，重新生成 `dist` 与 `release/echo-agent-0.17.0.jar`。

## 0.16.2 紧急修复（2026-12-23）

- 修复 app 启动异常退出（含宿主未返回退出码 `status=None`）后旧 Agent `ready` 绿色状态与旧 Mapper 刷新回执残留：面板优先显示启动失败，区分退出码未知与实际退出码，隐藏过期绿色和旧 Mapper 反馈，提示到 Debug 控制台查看输出且不猜测原因；失败可重试，后续成功启动自动恢复。
- 新增极简引擎切换入口（复用 `engine-select`）：用户可主动选择内置 Echo 热更新（普通 Java 启动、`debug=false`、无断点、`mode=reload`）或切回 Debug 宿主热更新；运行中禁止切换且不停止服务，引擎不可用直接报错不静默降级；切换后提示重载插件/重启 OpenIDEA 并重启服务生效。
- 内置 Echo 切换复用同一份启动模块依赖缓存与 Exploded `@argfile` 启动路径，保留 Spring profile、依赖缓存与 Agent 参数，不因切换回落旧 JAR；不硬编码 JDWP 端口，Debug 继续显式请求 Java 调试器。
- 新增/更新回归测试覆盖旧 `ready` + 异常退出隐藏、未知退出与实际退出码区分、重试恢复、Debug/内置 Echo 切换与启动配置、运行中禁止切换、Exploded/profile/缓存/Agent 参数保留且不重启；版本号同步 0.16.2，重新生成 `dist` 与 `release/echo-hot-reload-0.16.2.oiplugin`、`release/echo-agent-0.16.2.jar`（保留历史产物）。

## 0.16.1 紧急修复（2026-12-23）

- 移除热更新失败、宿主重定义错误、结构/资源变更与 Agent `restart_required` 的自动停服和自动重启链；旧持久化 `restart_pending` 兼容忽略并在下次保存时清除。以上情况仅保留简短原因提示，不调用停止运行、不创建新 run，保留原服务供修复后手动重试，不误报成功。
- Debug 引擎所有实际 app 启动入口（运行服务、依赖就绪回调、package 完成后）统一向宿主传 `debug=true`，并在本地 SDK 的 `ExecutionConfigurations` 中为 `app` 配置显式声明 `Debugger::Launch { language: "java" }`；不硬编码 JDWP 端口，调试启动失败时明确提示且不静默降级为普通运行。其他引擎与编译、打包、依赖、javac、修复、检查等辅助命令保持不调试。
- Exploded/NeedsDeps 模式跳过旧 JAR 落后检查与提示，避免无 JAR 启动误报。
- 更新原自动重启测试为验证不停止、无新 run 与简短提示，并覆盖各 app 入口的 debug 参数与失败恢复；版本号同步 0.16.1，重新生成 `dist` 与 `release/echo-hot-reload-0.16.1.oiplugin`、`release/echo-agent-0.16.1.jar`（保留历史产物）。

## 0.16.0 预览版（2026-12-23）

- 智能防抖：自动编译开启时 `document-changed` 使用 800ms 末次防抖，`file-saved` 目标 100ms（受 OpenIDEA `schedule` 250ms 最小时隔约束，实际最快 250ms），`files-changed` 批量事件与超阈值合并仍保持 1200ms；同内容保存已在待编译队列时只提前截止时间、不重复入队，暂停、手动立即编译、编译中改动合并补一轮与 64 个不同 Java 阈值行为保持不变，状态栏/提示文案同步新防抖口径。
- Debug Mapper XML 自动刷新：仅 `debug` 引擎且编译判定为非结构性 Mapper XML 变更时，资源编译同步成功后复用 `refresh_current_agent` 现有 `target+seq` 协议自动向当前项目 refresh-only 且支持回执的 Echo Agent 请求刷新；发送请求不等于生效，仅在回执 `request_target`/`request_seq` 匹配且 MyBatis XML 真实 `reloaded > 0` 时显示成功，跳过/失败/等待超时/无 Agent/旧协议均在面板简短提示可手动重试。与 Java 方法体混改时保留宿主 `debug.reloadChangedClasses` 交接；Mapper 场景禁止自动停服，保留手动「刷新 Spring（当前 Agent）」；普通 Java 类重定义事件仍不自动发送刷新请求；同一编译序号不重复请求，新变更使用新序号避免丢失。
- 静默成功：普通编译/自动 Mapper 刷新成功只更新状态栏与提示，不新增成功通知；保留编译失败、结构重启与需要重启服务等重要错误/警告，不新增面板。
- 回归覆盖：新增/更新防抖档位与同内容保存提前、Mapper XML 自动请求、`target+seq` 匹配且真实 XML 重载成功判定、跳过/失败/超时/无 Agent/旧协议手动重试提示、Java 方法体混改保留宿主交接、Mapper 不自动停服与普通成功静默测试；版本号同步 0.16.0，内嵌 Echo Agent 0.16.0，生成 `dist` 与 `release/echo-hot-reload-0.16.0.oiplugin`、`release/echo-agent-0.16.0.jar`（保留历史产物）。
- 二次纠偏：宿主 Java 类重定义事件不再用 `request: None` 覆盖尚未结算的自动 Mapper 刷新请求，Java 成功/失败事件无论到达在回执前后都可与 Mapper 请求/回执分别查询，宿主错误仍正常提示且不把 Mapper 成功等同 Java 成功；纯 Java 事件仍不写刷新请求。普通 Java 重定义成功改为仅状态展示，不再弹「类已重定义，Spring 未刷新」，仅保留实际错误与旧协议警告；自动 Mapper 提示去除 UUID/序号与重复长说明，手动刷新详细诊断保留。同内容保存只在能提前截止时间时更新 `dirty_at`，不重复重置已排定的 250ms 下限宿主定时器，批量 1200ms 阈值不变；补充混合事件前后回执、静默成功/旧协议警告、同内容保存不推迟与定时器不重置回归测试。

## 0.15.2 预览版（2026-12-22）

- Windows 路径稳定性：路径比较按平台语义忽略大小写，同时保留配置模块与事件文件的原始拼写用于文件读取、待编译入队与编译复检；修复 `ruoyi-oaV2` 等含大写模块路径在事件入队到编译产物复检链路中丢失大小写导致模块匹配失败的问题。
- 文件级复检纠偏：`issue_matches_checked_file` 不再用单文件局部成功清除 `classes 目录不存在` / `classes 无 class 文件（仅资源或空）` 等模块级异常；单文件缺失准确记录文件级 `classes 缺少源码声明路径对应的 class：…` 原因，修复该文件后可恢复清除且不影响未复检异常。
- 增量迁包误判修复：仅当增量诊断出现疑似同名迁包冲突时，才在同模块按同名源码核对是否存在合法声明旧包路径的其他源码；存在则不算残留，不存在时保留真实迁包残留检测与清理流程。
- Maven reactor 缓存热路径：文件级诊断直接复用按项目隔离的 reactor 模块缓存，不再逐个读取校验 POM；订阅根及嵌套 `pom.xml` 的 `file-saved`/`files-changed`，并在无关文件过滤前使缓存失效；保留配置保存、项目关闭重开、插件激活清理与手动「检查编译产物」直接读取最新 POM 的失效语义。
- 大批量文件事件：单批不同路径超过阈值时限制同步指纹读取，直接合并全部路径到待编译集合且强制下一次走一次 Maven 增量编译，不遗漏更新、不丢失 `.echo-agent/status.json` Agent 状态处理，暂停状态不入队不编译；普通单文件事件保持原有指纹读取与 javac 快路径。
- 大批量 Java 编译前后同步 IO 限制：待编译不同 Java 超过 64 个时，`capture_change_baseline` 与编译/快速编译退出的 `diagnose_java_files` 不再逐个同步读取源码或产物校验；仍保留全部待编译变更与单次 Maven 增量编译，保留原有编译异常；状态栏、面板与通知明确标记「待手动检查（N 个 Java）」并提示手动执行「检查编译产物」，不假报全量验证成功、不交接热重定义、不触发自动重启，也不丢失编译期间新到达的更新；手动检查、配置初始化与修复完成后清除该标记，单文件/不超过 64 个不同 Java 的正常流程不变。
- 新增回归测试覆盖 Windows 大小写与原始拼写链路、`ruoyi-oaV2` 模块路径、模块异常不被局部成功清除、单文件缺失文件级原因与恢复、同名合法类增量判定与真残留、reactor 缓存隔离与真实 POM 事件失效（含热缓存不读 POM 验证）、1000 个不同文件事件入队/触发编译/编译退出三阶段计时与零千文件同步读取、64/65 阈值边界、批量未核验保留旧异常且不自动重启/不丢新更新、暂停批量事件及正常单文件快路径；同步版本号 0.15.2 并生成 `dist` 与 `release/echo-hot-reload-0.15.2.oiplugin`、`release/echo-agent-0.15.2.jar`（保留全部历史产物）。未在真实 OpenIDEA 会话中安装联调。

## 0.15.1 预览版（2026-12-21）

- 修复 0.15.0 事件回调超时：`document-changed` / `file-saved` / `files-changed` 文件事件按项目合并批处理并去重同一路径，先按配置过滤无关路径；每个项目只读取一次配置与状态并持久化一次，暂停状态不读取源码指纹，保留 `.echo-agent/status.json` 的 Agent 状态处理。
- 移除保存事件里的编译产物扫描（`check_related`），保存/文件事件只入队变更不再遍历模块源码；完整产物诊断保留在显式「检查编译产物」与「一键修复」入口。
- 编译退出回调二次纠偏：普通 `compile` 退出与 `finalize_fast_success` 不再调用 `diagnose(Some(modules))` 遍历模块源码，改为只针对本次在途变更的 Java 文件直接校验对应 class 与同名迁包残留，复用既有声明包/class 判定规则；只替换被复检文件命中的旧异常，同模块及其他未复检异常继续保留且不会被误报为成功，空文件集合直接返回、禁止回退全仓扫描；手动检查与一键修复保持原有全量诊断功能。
- 面板 `render` 移除状态栏与上下文写操作，命令事件（切换自动编译、刷新状态等）仍正常发布状态栏与上下文。
- 新增事件处理耗时慢日志：超过 200ms 时记录毫秒耗时与事件类型（不包含源码/业务内容）。
- 新增回归测试覆盖文件事件批量合并/去重/无关路径过滤、暂停不读源码、大批量事件、编译退出仅检查本次变更目标并保留既有异常、大模块单文件普通编译与快速编译成功不扫描其他源码、目标校验错误传播与空集合不回退、显式检查仍全量覆盖、`render` 不写状态栏、慢日志事件类型与毫秒输出；同步版本号 0.15.1 并生成 `dist` 与 `release/echo-hot-reload-0.15.1.oiplugin`、`release/echo-agent-0.15.1.jar`（保留全部历史产物）。未在真实 OpenIDEA 会话中安装联调，真实 IDE 事件耗时仍需安装后复核。

## 0.15.0 预览版（2026-12-21）

- 启动依赖缓存后台化：Debug Maven 项目缺少 `.echo-agent/deps.cp` 或缓存指纹失效时，点击「运行服务」立即返回并在后台通过宿主运行配置执行启动模块的 `-pl <启动模块> -am compile dependency:build-classpath`，只读取启动模块 `target/echo-deps.cp` 落到 `.echo-agent/deps.cp`；同一项目重复点击合并，任务完成校验产物后只继续启动一次 app；失败清除忙态，可重试或改用显式外部 JAR。任务启动时记录缓存指纹，完成后指纹再次比对，配置/POM/JDK/启动模块变化导致的过期结果直接丢弃。
- 稳定运行配置与 @argfile：主类可确定的 Debug 项目统一用固定程序 `java` + 稳定文件路径 `@<项目>/.echo-agent/runtime.argfile`，JVM/Agent 参数、classpath、主类与程序参数全部写入 argfile；依赖后台生成后首次启动即生效，不再依赖宿主重新加载旧缓存配置。外部手选 JAR 保持原 `-jar` 参数，不改用 Exploded，也不触发自动打包。
- 统一实际启动模式：运行、准备、重启、修复与编译后交接统一按 `launch_mode` 判定；有效 Exploded 缓存存在时绝不触发 `package`（即使 `jar_stale` 为真或 target JAR 缺失），托管 JAR 打包仅在主类未知/普通兼容路径保留；编译后自动打包只保留 `maven-boot` 兼容路径，普通 Java 编译不强制打包。
- 后台快速编译：移除命令/事件回调内同步 `mvn dependency:build-classpath` 与 `javac` 调用；快速编译只基于启动模块 runtime 依赖缓存写稳定 `.echo-agent/javac.argfile`，由宿主运行配置 `javac` 在后台执行，保留增量文件集合与编译期新改动，重复点击去重；javac 失败或产物未就绪只回退一次后台 Maven 编译。运行前产物检查改为缓存问题优先、否则仅检查启动模块，不再全仓扫描。
- 真实传递依赖与本地 classes 替换：Exploded classpath 只纳入启动模块及其 Maven runtime 依赖链命中的本地模块 `target/classes`，按模块 POM 的 artifactId/version 移除并替换同名 artifact jar，未参与启动依赖链的启用模块不进入 classpath，classpath 去重且本地 classes 始终排在外来 jar 之前。
- 缓存失效与回归测试：依赖缓存元信息 `.echo-agent/deps.meta.json` 记录指纹与主类；指纹覆盖启动模块、启动模块/父 POM/配置模块 POM 链、Spring profile、JDK（javaPath/宿主 JDK）、Agent/启动/编译/模块等配置，普通 `.java` 方法修改不使缓存失效。新增冷暖启动、重复点击合并、失败重试、过期任务丢弃、项目隔离、无关模块排除、本地 artifact 替换、外部 JAR 保留、后台 javac 与回退、POM/profile/JDK/配置失效等单元测试，以及真实临时多模块 Maven + java/javac @argfile 实测脚本 `tests/startup-perf-015.ps1`。
- 版本号同步为 0.15.0，内嵌 Echo Agent 0.15.0；新增 `release/echo-hot-reload-0.15.0.oiplugin` 与 `release/echo-agent-0.15.0.jar`，保留全部历史产物。未在真实 OpenIDEA 会话中安装联调，真实 IDE 点击/首启行为仍需补测；MockHost 单元测试与真实 Maven/Java 脚本结果见 `VERIFICATION.md`。

## 0.14.1 预览版（2026-12-21）

- 修复点击「运行服务」触发 `plugin "local.jrebel-integration" timed out after 5s`：0.14.0 在 `run` 回调中同步调用 `mvn dependency:build-classpath` 生成 `deps.cp`，在 52 个 Maven 模块的项目上阻塞 WASM 回调超过 5 秒。现改为缺失 `.echo-agent/deps.cp` 时立即返回 `None` 走原有快速启动路径，不在回调内同步等待任何外部命令。
- 仅当项目已存在 `.echo-agent/deps.cp` 时才快速生成 `.echo-agent/runtime.argfile`；主类源码扫描范围收窄到启动模块的 `*Application.java` / `*App.java`，降低多模块项目热路径开销。保留 `deps_classpath_args` 供后续异步/显式生成使用。
- 版本号同步为 0.14.1，内嵌 Echo Agent 0.14.1；新增 `release/echo-hot-reload-0.14.1.oiplugin` 与 `release/echo-agent-0.14.1.jar`，保留全部历史产物。

## 0.14.0 预览版（2026-12-21）

- Exploded Classpath 零配置自动生成 `deps.cp`：新增 `exploded::deps_classpath_args` 构造串行 Maven `dependency:build-classpath` 参数（模块 POM 带 `-pl <module>`，根 POM 不带空 `-pl`，输出 `-Dmdep.outputFile=.echo-agent/deps.cp`，追加 `-DincludeScope=runtime`）。
- 新增 `exploded::ensure_argfile_ready` 并在 debug 运行前准备中接入：缺少 `.echo-agent/deps.cp` 时尝试用 Maven 自动生成并写出 `.echo-agent/runtime.argfile`；生成失败或无权限时静默回退原有 `-jar` / `maven-boot` 启动路径。
- 版本号同步为 0.14.0，内嵌 Echo Agent 0.14.0；新增 `release/echo-hot-reload-0.14.0.oiplugin` 与 `release/echo-agent-0.14.0.jar`，保留全部历史产物。

## 0.13.2 预览版（2026-12-21）

- Debug 启动命令正式接入 Exploded Classpath：项目存在 `.echo-agent/deps.cp` 且成功生成 `.echo-agent/runtime.argfile`，并能从 `java_args`、POM `<mainClass>`/`<start-class>` 或 `@SpringBootApplication` 源码解析出主类时，启动参数改用 `@<绝对路径 runtime.argfile>` + 主类，取代 `-jar <fat jar>`。
- 项目不存在 `.echo-agent/deps.cp` 或无法确定主类时，完全保持原有 `maven-boot` / `java` 启动参数不变；新增 1 项单元测试验证 `@runtime.argfile` 与主类生效且不含 `-jar`。
- 版本号同步为 0.13.2，内嵌 Echo Agent 0.13.2；新增 `release/echo-hot-reload-0.13.2.oiplugin` 与 `release/echo-agent-0.13.2.jar`，保留全部历史产物。

## 0.13.1 预览版（2026-12-21）

- 将 `exploded` 模块接入 Debug 启动配置生成链路：`configs` 在 `debug` 引擎且项目已存在 `.echo-agent/deps.cp` 时自动调用 `exploded::write_argfile`，生成 `.echo-agent/runtime.argfile`，并把所有已启用模块的 `target/classes` 排在依赖 classpath 之前。
- 未提供 `.echo-agent/deps.cp` 时完全不介入，保持既有 `maven-boot` / `java` 启动参数与默认路径不变；新增 1 项单元测试验证自动生成 argfile 且包含启用模块 `target/classes`、不包含未启用模块。
- 版本号同步为 0.13.1，内嵌 Echo Agent 0.13.1；新增 `release/echo-hot-reload-0.13.1.oiplugin` 与 `release/echo-agent-0.13.1.jar`，保留全部历史产物。

## 0.13.0 预览版（2026-12-21）

- 新增 `src/exploded.rs` Exploded Classpath 构建辅助模块：`build_classpath` 将所有已启用模块的 `target/classes` 规范化绝对路径排在依赖 classpath 之前，依赖按 Windows `;` / POSIX `:` 拆分、去重并过滤空项；`write_argfile` 生成 Java 9+ `@argfile`（`-cp` 加双引号包裹并转义反斜杠）写入 `.echo-agent/runtime.argfile`。
- 保留现有 `maven-boot` / `java` 启动逻辑不变，仅提供可单测的辅助能力；新增 2 项单元测试覆盖排序去重与 argfile 格式。
- 版本号同步为 0.13.0，内嵌 Echo Agent 0.13.0；新增 `release/echo-hot-reload-0.13.0.oiplugin` 与 `release/echo-agent-0.13.0.jar`，保留全部历史产物。

## 0.11.1 预览版（2026-12-21）

- 修复 refresh-only 无修改刷新误停服务：`MyBatisXmlReloader` 对 `jar:` / `classpath:` / `zip:` 等非本地文件 XML 资源不再计入 `restart_required`，存在本身绝不视为修改，改为单列 `skipped` 计数并在回执中清楚提示（非本地不可热更、存在不等于修改、不计为 reloaded）；仅 skipped 且无实际刷新时状态为 `refresh_skipped`，不报成功，也不置 `pending_restart`。
- 保留本地 `file:` XML 的完整热重解析、首次修改检测、按资源归属清理重复注册、无效 XML 保留原 SQL 与恢复能力；no-op 重刷不清空已加载 SQL，混合本地文件 + 17 份 jar 资源可只刷新本地并保留其余查询。
- 手动 Spring/XML 刷新回执不触发自动停服：插件 `handle_agent_status` 遇到 `refresh-only`、`class=spring` 或带刷新回执序号的状态一律不调用 `stop_run`，覆盖旧 Agent 残留 `pending_restart`、17 份 jar XML 误报、复杂 XML 与刷新失败；真正 reload 模式 Java 结构变化仍自动重启。显式修改不可热更复杂 XML 回执 `restart_required` 时面板提示手动重启且不自动停服；debug 下 Mapper XML 修改即使遇到旧 Agent 残留 pending 也只路由到手动刷新。
- 版本号同步为 0.11.1，内嵌 Echo Agent 0.11.1；新增 `release/echo-hot-reload-0.11.1.oiplugin` 与 `release/echo-agent-0.11.1.jar`，保留全部历史产物。

## 0.11.0 预览版（2026-12-21）

- 性能专项：SDK/WIT 检查确认 `file-saved` / `document-changed` / `files-changed` 均无手动/自动来源字段，无法区分主动保存；所有自动内容变更统一使用 **1200ms 末次防抖**，改用宿主 `schedule` 定时器（同一项目重复调度覆盖旧定时器，移除事件回调内 sleep/编辑器轮询与 5 秒阻塞等待），同内容保存回声按指纹忽略、不重复入队，手动「编译更新」仍立即执行。
- 编译中改动不丢失：Maven 编译开始时记录在途源码/资源快照；编译期间新到达的改动保留到后续合并编译一次，编译失败时将快照并回待编译集合以便手动重试；保留编译防并发、失败重试与多项目定时器/窗口归属隔离。
- Mapper XML 分流：仅 `debug` 引擎且存在新版 `refresh-only` Echo Agent（`status.json` 支持回执、无待重启）且本次只变更 MyBatis `<mapper>` XML、无 class 结构变更时，跳过自动重启并提示手动执行「刷新 Spring（当前 Agent）」由真实 `MyBatisXmlReloader` 重载；不自动写刷新请求、不假报成功，其他 XML/资源与结构变化继续按原规则重启。
- 轻量分段时间证据：插件记录并显示「变更到编译」「编译」「交接到重定义事件」毫秒数，不记录源码/XML 内容；Agent `status.json` 增加 `refresh_ms`、`spring_ms`、`xml_ms`，重载记录显示 Spring/MyBatis XML 刷新耗时。
- MyBatis XML 刷新纠偏：`MyBatisXmlReloader` 改为按每个 `Configuration` 的内容哈希判断变化，首次刷新即可重载第一次修改（不再只记 mtime 基线）；支持标准 MyBatis-Spring `file [绝对路径]` 与 `file:` URL；按资源归属清理旧 `MappedStatement` 并重建 StrictMap 短名别名，修复 `Mapped Statements collection already contains key` 且不破坏其他 namespace 的同名 id；无效 XML 预检失败时保留旧 SQL 并可重试；jar/classpath XML 或含 `cache`/`cache-ref` 的复杂映射回执 `restart_required`，面板提示需要重启服务。
- 文档与基准：`README.md`、`VERIFICATION.md` 修正 0.11.0 首次 XML 刷新基线限制说明；`tests/bench011` 覆盖标准 `file [绝对路径]` 与 `file:` URL 两类路径首次/多轮重载、无效 XML 保留旧查询与恢复，输出不含本机路径的中文报告 `target/bench011/report.md`。
- 版本号同步为 0.11.0，内嵌 Echo Agent 0.11.0；新增 `release/echo-hot-reload-0.11.0.oiplugin` 与 `release/echo-agent-0.11.0.jar`，保留全部历史产物。

## 0.10.4 预览版（2026-12-21）

- 修复 JDK 17 下 Spring 上下文探测被静默吞错：`SpringRefresher.refresh` 将 `LiveBeansView` 与 `collectAdminMBeanContexts` 的失败原因收集到诊断列表，最终找不到上下文时在返回消息中附带诊断信息。
- `collectAdminMBeanContexts` 先通过公开 JMX API 检查 `org.springframework.boot:type=Admin,*` MBean 是否存在并记入诊断；`mbsInterceptor` 反射失败时记录异常类名（如 `InaccessibleObjectException`），不再静默忽略。
- 版本号同步为 0.10.4，内嵌 Echo Agent 0.10.4；新增 `release/echo-hot-reload-0.10.4.oiplugin` 与 `release/echo-agent-0.10.4.jar`，保留全部历史产物。

## 0.10.3 预览版（2026-12-21）

- 新增 `SpringApplicationAdminMXBeanRegistrar` MBeanServer 兜底探测，并在 `EchoAgent.premain` 默认开启 `spring.application.admin.enabled=true`（不覆盖用户显式值），解决 Spring Boot 2.7 下 `LiveBeansView.applicationContexts` 为空的问题。
- 版本号同步为 0.10.3，内嵌 Echo Agent 0.10.3；新增 `release/echo-hot-reload-0.10.3.oiplugin` 与 `release/echo-agent-0.10.3.jar`，保留全部历史产物。

## 0.10.2 预览版（2026-12-21）

- 修复真机实测发现的 `No active Spring application context found` 问题：在 `EchoAgent.premain` 中，若未显式设置 `spring.liveBeansView.mbeanDomain`，默认设为 `echo`，使 `LiveBeansView.applicationContexts` 正常注册活动上下文，`SpringRefresher` 与 `MyBatisXmlReloader` 可直接命中 `yudao-server` 容器。
- 版本号同步为 0.10.2，内嵌 Echo Agent 0.10.2；新增 `release/echo-hot-reload-0.10.2.oiplugin` 与 `release/echo-agent-0.10.2.jar`，保留全部历史产物。

## 0.10.1 预览版（2026-12-21）

- 为 `MyBatisXmlReloader` 增加成功/失败控制台日志输出，便于在 OpenIDEA Run/Debug 控制台直接确认 Mapper XML 热重解析结果。
- 版本号同步为 0.10.1，内嵌 Echo Agent 0.10.1；新增 `release/echo-hot-reload-0.10.1.oiplugin` 与 `release/echo-agent-0.10.1.jar`，保留全部历史产物。

## 0.10.0 预览版（2026-12-21）

- 新增 `MyBatisXmlReloader`（零依赖反射实现）：在 `EchoAgent` 执行 Spring 刷新时，自动检测 `SqlSessionFactory` 中已修改的 `file [...]` / `file:` Mapper XML 资源并调用 `XMLMapperBuilder.parse()` 热重解析；无 MyBatis 或无变更时安全跳过。
- 版本号同步为 0.10.0，内嵌 Echo Agent 0.10.0；新增 `release/echo-hot-reload-0.10.0.oiplugin` 与 `release/echo-agent-0.10.0.jar`，保留全部历史产物。

## 0.9.2 预览版（2026-12-21）

- 配置文案一致性修复：将 `settings.schema.json` 中残留的 `0.8.12` 内置 Agent 版本提示同步为 `0.9.2`。
- 补充 `running_agent_pid` 单元测试，覆盖在线/停止/缺字段场景。
- 版本号同步为 0.9.2，内嵌 Echo Agent 0.9.2；新增 `release/echo-hot-reload-0.9.2.oiplugin` 与 `release/echo-agent-0.9.2.jar`，保留全部历史产物。

## 0.9.1 预览版（2026-12-21）

- 状态与排障透明度优化：在「上次状态未确认」提示及旧版 Agent 协议详情中直接透出 `status.json` 记录的旧服务 `PID`，方便快速定位并停止占用 JAR 或挂着旧 Agent 的进程。
- 版本号同步为 0.9.1，内嵌 Echo Agent 0.9.1；新增 `release/echo-hot-reload-0.9.1.oiplugin` 与 `release/echo-agent-0.9.1.jar`，保留全部历史产物。

## 0.9.0 预览版（2026-12-21）

- Fat Jar 打包失败兜底：新增 `redefined::running_agent_pid`，当 `mvn package` 失败且 `status.json` 仍报告旧服务 JVM 在线时，明确提示具体 `PID` 及目标 JAR 可能被占用（Windows 无法覆盖），引导先停止旧服务再重试，不再只报泛化的“目标文件未生成”。
- 版本号同步为 0.9.0，内嵌 Echo Agent 0.9.0；新增 `release/echo-hot-reload-0.9.0.oiplugin` 与 `release/echo-agent-0.9.0.jar`，保留全部历史产物。

## 0.8.12 预览版（2026-12-18）

- 编译前后解析本次改动 Java 源码对应 class（主类、嵌套/局部类）的 ABI：只比较字段/方法签名、修饰符、父类/接口与结构属性，忽略方法体 `Code`、`BootstrapMethods`、`MethodParameters` 与合成成员（lambda 方法、`$assertionsDisabled` 等），只改方法体继续走热更新。
- 检测到结构变更（新增/删除字段或方法、签名/修饰符/父类/接口/注解变化、新增类）或 `src/main/resources` 资源（Mapper XML/配置）变更时跳过热更新并自动快速重启：受管服务运行中时通过 `stop_run` 停止旧服务，Debug 项目内 JAR 模式先重打 JAR 再自动启动，新进程 `RunStarted` 后确认生效；未跟踪到实例但 Agent 状态显示 JVM 仍存活时提示手动停止重启。
- 热更新失败自动降级：宿主 `java-classes-redefined` 失败、`debug.reloadChangedClasses` 命令失败、Echo Agent 报告 `restart_required`/`pending_restart` 时同样自动重启；同一编译序号不重复触发，重启等待不再卡住状态栏。
- 启动服务时核对实际启动 JAR 与最近成功编译时间，落后时提示正在运行旧 JAR；面板/状态栏显示最近变更分类与自动重启状态。
- 版本号同步为 0.8.12，内嵌 Echo Agent 0.8.12；新增 `release/echo-hot-reload-0.8.12.oiplugin` 与 `release/echo-agent-0.8.12.jar`，保留全部历史产物。

## 0.8.11 预览版（2026-12-18）

- 修复 Windows 上仅修改 `package` 声明大小写（如 `jjv3/jjcontact` → `jjV3/jjContact`）被误报为“同名迁包残留”：Windows 文件系统不区分大小写，旧拼写 `exists` 命中的是新声明的同一个 class，不是旧产物残留。
- 产物槽位比较改为按项目根路径语义判断：盘符与 UNC 路径下仅 ASCII 大小写不同的 class 路径视为同一物理槽位；真正的跨包残留以及区分大小写文件系统上的大小写不同产物仍按原规则报告。
- 不改变 fast javac 校验、诊断、运行/打包前拦截及用户确认后的一键修复流程；新增 Windows 同槽位、POSIX 真实残留回归测试（Windows 根的用例按 `rel_from_abs` 的小写路径键读取 MockHost 文件）。
- 版本号同步为 0.8.11，内嵌 Echo Agent 0.8.11；新增 `release/echo-hot-reload-0.8.11.oiplugin` 与 `release/echo-agent-0.8.11.jar`，保留全部历史产物。

## 0.8.10 预览版（2026-12-18）

- 修复同一 Maven 模块内源码 `package` 声明迁包后，`target/classes` 同时残留旧目录路径 class 与新声明路径 class，导致 Spring 扫描出现同名 Bean 冲突（`ConflictingBeanDefinitionException`）的问题。
- 以源码 `package` 声明为准：fast javac 产物校验核对声明路径 class；诊断检查声明路径 class 并在旧目录路径 class 仍存在且无合法旧包源码时报告同名迁包残留；忽略注释中的 `package`、合法同名类、生成源码、内部类与无包源码，无法确认时不删除/不误报；保存时仅检查相关模块，避免每次全仓扫描。
- 手动检查与 Echo 面板运行/打包前均执行产物闸门：发现异常时在面板明确异常模块、旧产物路径与新声明路径，并拦截宿主类重定义交接、打包与启动。
- 一键修复仅在用户确认后备份隔离旧产物字节到 `.echo-agent/repair-backup/*.hex`，对异常模块执行受限模块级 Maven `clean compile`（仅 `-pl <异常模块>`，严禁 `-am`、全局 clean 和删除用户文件）；复检通过后重打启动 JAR 并保留 `jar_stale` 防复用脏包，失败不误报、可重试。
- 新增回归测试与真实临时 Maven + Spring Boot 同名 Bean 复现脚本 `tests/stale-package-maven.ps1`，覆盖脏 jar 复现、受限重建后仅注册正确类与打包 jar 校验。
- 版本号同步为 0.8.10，内嵌 Echo Agent 0.8.10；新增 `release/echo-hot-reload-0.8.10.oiplugin` 与 `release/echo-agent-0.8.10.jar`，保留全部历史产物。

## 0.8.9 预览版（2026-12-18）

- 修复 Debug 引擎在 `java -jar` 目标 JAR 不存在时仍直接启动的问题：当 `launch=java` 的 `-jar` 指向项目内已配置 Maven 模块的 `target/*.jar`（以及原有 `launch=maven-boot` 的 fat jar）且目标缺失或过期时，插件面板「运行服务」与右上角运行按钮先串行执行 `package`，完成后按项目根用 `exists/stat` 核实真实目标存在才启动一次服务；打包失败或退出 0 但目标仍缺失时提示准确绝对路径、保持重试入口与 `jar_stale`，不会误启动或重复启动。
- 打包参数从 `compile_args` 移除 `-T/--threads` 并行标志实现串行，把 `compile` 目标替换为 `package`，没有 `compile` 目标时在末尾追加 `package` 而不覆盖末尾参数；保留 `-pl/-am` 模块选择、Maven profile 与其他参数。默认编译参数同步移除 `-T 1C`，改为串行构建。
- 本地启动准备 `package` 时，若参数含默认 `-DskipTests` 或 `-DskipTests=true` 且未显式设置 `maven.test.skip`、没有明确测试意图（`-DskipTests=false`、`-Dmaven.test.skip=false`、`-Dtest=...`），自动补 `-Dmaven.test.skip=true` 跳过测试源码编译，保留原参数与明确测试意图；OA 实测 `InspectionLookupQueryTest` 引用不存在方法导致 `-DskipTests package` 测试编译失败，补此参数后 `package` 与启动 JAR 校验通过。
- 首次无 JAR 时 `debug` 启动路径与打包后校验目标保持一致：`maven-boot` 按 POM 推导预期 fat jar，`launch=java` 的项目内 `-jar` 统一规范化为项目根相对路径；`configs` 中 app 仍保留模块 Spring Profile 与 `cwd=项目根`。
- 仅处理项目内 Maven 模块 `target` 产物；外部/手选 JAR 路径原样保留，不替换、不自动打包。普通「编译更新」不强制打包（`launch=java` 只记录 jar 过期，下次运行前校验；`maven-boot` 原有后台重打行为保留）。
- 路径核实使用 `exists/stat`，不读取大 JAR 内容，规避 SDK `read_bytes` 单次 16 MiB 上限。说明宿主直接运行缓存配置不经过插件 `run` 命令、插件无法启动前拦截的限制。
- 版本号同步为 0.8.9，内嵌 Echo Agent 0.8.9；新增 `release/echo-hot-reload-0.8.9.oiplugin` 与 `release/echo-agent-0.8.9.jar`，保留全部历史产物。

## 0.8.8 预览版（2026-12-18）

- 编译可靠性：按已配置的 Maven 模块识别实际存在 Java 源文件但 `classes` 目录不存在或没有任何 class 的异常（含仅资源目录、避免空聚合模块误报）；在初始化、手动检查、编译失败/输出异常以及保存相关模块时触发检查。面板展示异常模块、目标目录与简短原因，并提供「检查编译产物」「一键修复」。
- 目标产物校验：`javac` 退出 0 后核对本次目标 class 是否存在，Maven 编译退出 0 后复检已配置模块产物；产物异常时禁止假报编译成功，禁止 `debug.reloadChangedClasses` 交接。诊断记录只陈述事实与原因，不猜测或归因未知删除者。
- 一键修复：沿用项目 Maven、profile 与模块参数并串行 compile（移除 `-T/--threads`），按异常模块追加 `-pl ... -am`；不执行全局 clean、不删除用户文件。仅对异常模块 `target/maven-status/maven-compiler-plugin/compile/default-compile/{inputFiles,createdFiles}.lst` 先备份为 `.echo-repair-backup` 再清空以失效增量状态，完成后复检 class；失败恢复原增量状态并允许重试。实测 Maven compiler 3.11.0：`-Dmaven.compiler.useIncrementalCompilation=false` 只编译 stale 源且不重写增量列表，清空异常模块增量列表后默认 incremental 会输出 `Changes detected - recompiling the module! :source` 并重写状态，是可靠的按模块强制重编方式。
- 修复复用项目忙态阻止重复点击；修复期间保存的改动保留并合并为后续编译；保持自动开关与多项目诊断/修复状态隔离。新增 `tests/compile-reliability-maven.ps1` 多模块 Maven 实测（残留增量状态 + 丢 class 恢复、无关模块产物不变、失败与重试）。
- 核查 `target/openidea-src` 与宿主 SDK/前端证据：未发现 `hotswap.ts`、`actions.ts` 或 `runtimeUi` 命令参数支持 `built: true`，`run.start` 仅接收配置 id、附加参数与 `runStartOptions`（debug/outputMode），不猜测 API；保持快速编译后仅一次交接并在异常时禁止交接。
- 版本号同步为 0.8.8，内嵌 Echo Agent 0.8.8；新增 `release/echo-hot-reload-0.8.8.oiplugin` 与 `release/echo-agent-0.8.8.jar`，保留全部历史产物。

## 0.8.7 预览版（2026-12-18）

- 热重载失败恢复与状态聚合：Echo Agent 把一次扫描内的所有类结果合并为一条状态；同批好类成功、坏类结构变更失败或仍有未解决失败时写 `partial_reload`，后续无关类成功不会覆盖成 `reloaded`。结构变更明确提示需要重启服务并保留旧方法体；恢复为兼容方法体后重新热更新并清除待重启/失败状态，回到 `reloaded`（全部成功）。
- 面板与记录区分部分成功/全部成功/需要重启；同批失败状态不再重复堆叠同一行日志；旧版状态文件即使写 `reloaded` 但带 `pending_failures`/`pending_restart` 也按部分成功处理，避免过期成功提示。`echo` 重载记录列出未应用变更详情；Spring 刷新失败保留 `refresh_failed`、目标 UUID/seq 与具体异常原因并在面板显示「Spring 刷新失败」。
- Windows 稳定性：`status.json` 写入/替换在外部读取者短暂占用时重试最多 20 次（间隔 25ms），避免单次 `AccessDeniedException` 丢弃回执留下过期状态。
- 保留旧 refresh-only 协议拒绝发送与 debug 仅手动刷新/不自动写请求保护。新增仓内可重跑回归脚本 `tests/run-regression.ps1` 与离线 Spring 夹具：同进程 100 次预编译方法体更新及耗时/失败统计、中途结构变更与恢复、同批好坏类、双项目隔离、Spring 成功/失败回执与工具栏 618 组条件组合。
- 版本号同步为 0.8.7，内嵌 Echo Agent 0.8.7；新增 `release/echo-hot-reload-0.8.7.oiplugin` 与 `release/echo-agent-0.8.7.jar`，保留全部历史产物。

## 0.8.6 预览版（2026-12-18）

- 多项目隔离与并行：项目配置、自动编译状态、重载记录、cp 缓存与内置 Agent 偏好统一按完整规范化项目根隔离；Windows 盘符/UNC 大小写、斜杠、`\\?\` 前缀与 `.` 段归一到同一项目，同名目录不碰撞；旧版存储键兼容读取并迁移；超长根使用 128 位哈希键，避免宿主 256 字节存储键上限。
- 消除跨项目误显示运行中/无法启动：RunStarted/RunExited 按各项目跟踪 id 与请求占位归属，窗口上下文仅作主项目优先；迟到或错误归属事件不会写入另一个项目，A 退出不影响 B；文件事件按路径最长前缀归属；定时器按项目 id 路由，窗口已切换时不在错误窗口触发重定义命令；`project-closed` 清理该项目瞬态请求/忙碌 id 并保留开关与编译历史。
- 窗口状态与全局中性：`set_context`/窗口状态项只向当前命令/事件所属窗口发布；插件激活、全局定时器与项目关闭时全局状态项与全局上下文保持中性，不再通过 `auto-active-root` 把某个项目状态广播到所有窗口。
- 过期持久化状态：瞬态运行/编译 id 记录插件实例确认标记；旧存储缺少标记或来自旧实例时状态栏与面板显示「上次状态未确认」，不冒充运行中、不自动解锁；新的宿主 RunStarted/RunExited 可接管，仍可手动「重新同步」清除本地占位且不停止进程。保留快速双击防重、debug 手动刷新与旧 refresh-only 协议拒绝保护。
- 版本号同步为 0.8.6，内嵌 Echo Agent 0.8.6；新增 `release/echo-hot-reload-0.8.6.oiplugin` 与 `release/echo-agent-0.8.6.jar`，保留全部历史产物。

## 0.8.5 预览版（2026-12-18）

- 旧 refresh-only 协议保护与可用性升级：缺少 `request_target` / `request_seq` 回执字段的旧 Agent 仍禁止发送刷新请求；面板只显示「Agent 版本过旧」与「使用内置 Agent」动作，UUID 与原始错误移入详情（折叠详情与查看重载记录），不再堆叠长提示。
- 新增按项目生效的「使用内置 Agent」选项：仅为当前项目持久化优先内置 Agent（storage 按项目根隔离），保留原 `echoAgentJar` 手选路径不修改，并提供「恢复原设置」动作；启动参数立即按该偏好生成，提示需完全重载插件并重启服务，不自动重启；持久化/校验失败如实报错，不假报成功。
- 面板体验：稳定运行时运行按钮不再持续转圈/忙态，仅准备启动与编译中忙碌；消除重复的运行状态提示；复核启动、失败、开关切换与插件重载后的状态栏和工具栏上下文同步。
- 版本号同步为 0.8.5，内嵌 Echo Agent 0.8.5；新增 `release/echo-hot-reload-0.8.5.oiplugin` 与 `release/echo-agent-0.8.5.jar`，保留全部历史产物。

## 0.8.4 预览版（2026-12-18）

- 顶部三按钮随状态实时切换，无需打开面板：插件通过 `host::set_context` 写入 `plugin.local.jrebel-integration.run-state` / `compile-state` / `auto-enabled`，mainToolbar 用互斥 `when` 在静态图标命令间切换；运行绿播放 → 启动中琥珀沙漏 → 运行中绿色脉冲线（不暗示停止），编译蓝锤 → 琥珀沙漏 → 绿勾/红叹号（点击结果可再编译），自动紫底白闪电 → 灰色斜杠闪电 → 未知中性兜底（自动未知不误报关闭）。
- 保留原命令 ID `run` / `compile` / `auto-toggle` 与快捷键；新增状态变体命令标记 `hidden = true` 并复用原 handler，避免污染命令面板；`activation` 增加 `on-startup-finished`，`activate` 早期恢复上下文，启动恢复、开关切换、运行/编译始末失败、重置与重新同步统一更新上下文与状态栏，自动开关在其他动作期间持续可见。
- 新增 7 枚 16×16 状态 SVG：`run-preparing`、`run-running`、`compile-compiling`、`compile-ok`、`compile-failed`、`auto-toggle-off`、`auto-toggle-unknown`；原三枚图标字节保持不变。`set-context` 与 `hidden` 命令不需要新增权限，不改变运行语义与安全限制。
- 验收：用宿主 `src/platform/context.ts` 原求值器对打包 manifest 跑 618 组缺省/未定义/布尔/非法类型组合，始终恰好 3 个正确顺序按钮；Rust 回归测试覆盖变体点击与状态转换；`target/ui-check` 提供真实 SVG 同尺寸预览 HTML 与求值结果。
- 版本号同步为 0.8.4，新增 `release/echo-hot-reload-0.8.4.oiplugin` 与 `release/echo-agent-0.8.4.jar`，保留全部历史产物。

## 0.8.3 预览版（2026-12-18）

- 交互质量专项：状态栏紧凑显示真实自动开关、当前动作与上次编译耗时（如「自动开 · 编译完成 2.3s」）或「自动关 · 编译失败」，完整时间、上次成功时间与运行/编译详情放进 tooltip；普通成功编译/打包不再连续弹 Info 通知，仅更新状态栏、tooltip 与面板提示。
- 修复卡忙与状态过期：`RunStarted("compile")` 可在插件重载后找回丢失的编译 id；`RunExited` 严格按 `config` + 跟踪 id 结算，其他 Run 配置或其他实例的退出不再误清编译/运行/打包状态；宿主拒绝启动（含打包后自动启动 app）会清除请求占位并给出可重试错误；插件激活时用上次项目状态恢复全局状态栏，避免停在静态「关」。
- 手动「重新同步」入口（`resync-state`）：无法向宿主确认请求是否仍活跃时不猜测性自动解锁；面板按钮仅清除本地卡住的请求占位/忙态并重读状态文件，绝不调用 `stop_run` 或终止进程，不清除开关、耗时与既有编译结果。
- 面板自动编译按钮增加点击即时的忙态/「处理中」反馈与 Enter/Space 键盘激活（防重复触发），保留 hover/active/focus-visible/`aria-busy` 与 `prefers-reduced-motion`；保留 debug 手动 Spring 刷新、旧 refresh-only 协议拒绝保护与三枚静态彩色 SVG 图标。
- 版本号同步为 0.8.3，新增 `release/echo-hot-reload-0.8.3.oiplugin` 与 `release/echo-agent-0.8.3.jar`，保留全部历史产物。

## 0.8.2 预览版（2026-12-18）

- 顶部 run / compile / auto-toggle 点击交互：通过原生状态栏、面板即时刷新和必要短通知显示真实状态；运行与编译区分已请求、进行中、完成/失败；运行请求先落盘占位并跟踪 RunStarted/RunExited，快速双击不会重复启动服务；编译进行中忽略重复点击、不并发也不额外排队，失败或结束后清除忙态并可重试；自动编译每次切换立即在状态栏显示真实「自动开/关」，并刷新面板、不重复弹窗。
- 面板按钮补充 hover、active、focus-visible、disabled 忙态与 `aria-busy`，点击 run/compile 时先进入本地忙态；全部颜色沿用主题变量，新增 `prefers-reduced-motion` 降低动效规则。
- 核实 `target/openidea-src` 与 SDK：`CommandDecl` 仅含 id/title/icon/category/when/hidden，mainToolbar 菜单声明没有按压/悬停/开关动态状态接口，且本快照无宿主前端源码；本轮不改宿主、不依赖被过滤脚本，保持三枚彩色 SVG 图标不变。
- 版本号同步为 0.8.2，新增 `release/echo-hot-reload-0.8.2.oiplugin` 与 `release/echo-agent-0.8.2.jar`，保留全部历史产物。

## 0.8.1 预览版（2026-12-18）

- mainToolbar 三个按钮改为包内 SVG 图标：运行服务=绿底白三角 `icons/run.svg`，编译更新=蓝底白锤 `icons/compile.svg`，自动编译=紫底白闪电 `icons/auto-toggle.svg`；圆角高对比、填满可用图标区，灰度/单色退化下仍凭形状可辨，原命令标题与提示不变。`build.ps1` 打包时包含 `icons/`。
- Debug 状态修复：新的 `status.json` 优先于历史“无 Agent/已停止”原因；RunStarted/RunExited、`.echo-agent/status.json` 变化与类重定义事件自动刷新 modules 视图，面板新增轻量「刷新状态」按钮。
- 旧版 refresh-only Agent 的 `status.json` 缺少 `request_target` / `request_seq` 回执字段时，提示切换到内置 Echo Agent 并重启服务，禁止发送刷新请求，也不修改 `echoAgentJar` 配置。
- 合并重复的“无 Agent”提示前缀；模块区改为默认可折叠，≤8 个模块时不再渲染隐藏的展开按钮，编译按钮占满整行避免半行空按钮。
- 版本号同步为 0.8.1，新增 `release/echo-hot-reload-0.8.1.oiplugin` 与 `release/echo-agent-0.8.1.jar`，保留全部历史产物。

## 0.8.0 预览版（2026-12-18）

- 构建时把 Echo Agent 0.8.0 字节内嵌进 wasm；插件按版本释放到插件私有数据目录 `echo-agent-0.8.0.jar` 后使用，不再自动加载项目 `.echo-agent` 中的 JAR，也不回落到旧的无版本 `echo-agent.jar`。用户手填的 `echoAgentJar` 仍始终优先。
- 独立打包：安装包改为 `release/echo-hot-reload-0.8.0.oiplugin`，新增 `release/echo-agent-0.8.0.jar`，构建脚本不再删除历史 `.oiplugin` 或覆盖旧 `release/echo-agent.jar`。
- 版本号同步为 0.8.0，品牌统一为 Echo Hot Reload，插件 ID 保留原 `local.jrebel-integration`；首页快速开始、兼容条件（Plugin API `^1.23`）、权限、引擎限制、手动 Spring 刷新、升级回退与故障说明重写；旧版更新记录迁移到本文件；包内移除相互冲突的 `docs/plan.md`。
- 控制台首次使用增加简短快速开始；仍保留 Debug 宿主类重定义 + Spring 刷新、自动编译、重载记录与旧引擎迁移入口。

## 0.7.0

Spring Profile 改为自动跟随 Maven 面板。① 新增 `profile_mode=auto`（新项目默认）：实时读取 `.idea/workspace.xml` 中勾选的 Maven profile（如 `local`）；没有勾选项时用 POM `activeByDefault`，不把手动停用的 POM 默认值重新启用。自动值不写死，切换面板后下一次启动立即生效，无需重载插件。② 控制台顶部展示当前 Profile 与来源，点击「切换」可选择跟随、已发现 profile 或手动值；`profile_mode=manual` 的手动/空值覆盖自动，`jvm_args` 里的 `-Dspring.profiles.active=` 优先级最高。③ 旧配置自动迁移：真正的显式手动值保留，残留占位符或空值转自动。

## 0.6.6

修复旧配置残留 Maven 资源占位符导致启动失败。① `profile` 若为 `@profiles.active@` 或未解析的 `${...}`，不再当作真实 Spring profile；插件从启动模块 `pom.xml` 逐级向上查找父 POM，取 `<activation><activeByDefault>true</activeByDefault></activation>` 对应 profile 的 `profiles.active`（缺省用 profile id）。加载旧配置、手动编辑配置和生成启动参数都会校正，修复值自动写回；找不到默认值则留空、绝不输出占位符。② 保存/迁移提示明确：修改启动方式或参数后必须完全重载 Echo Hot Reload 插件（或重启 OpenIDEA）刷新宿主缓存的运行配置；仅改模块映射重启服务即可。

## 0.6.5

控制台界面与清理收口。① 模块长列表默认只显示前 8 项，支持搜索模块名/路径/类目录、展开与收起、全选、批量启用/停用（仍禁止全部停用），顶部操作区吸顶。② 顶部常驻最近一次重载结果，失败标红并显示错误；持久化保留最近 8 条成功/失败记录，可折叠查看。③ 引擎选择只保留 Debug 宿主热更新入口（旧项目可一键迁移）。（0.6.5 曾自动清理 release 旧包，0.8.0 起改为保留全部历史产物。）

## 0.6.4

补齐 `debug` 引擎的自动化闭环。① 自动编译成功后延迟 300ms 调宿主 `debug.reloadChangedClasses`，由 OpenIDEA/java-debug 完成类重定义；随后通过已订阅的 `java-classes-redefined` 事件通知 Echo Agent 刷新 Spring，插件不重复重定义类。② 记录 `.class` 已更新但 fat jar 仍过期；插件面板点「运行服务」时先重打再自动启动，宿主直接启动时则在编译成功后后台重打，服务运行中不覆盖在用的 jar、等停服后补打。

## 0.6.3

Echo JRebel 控制台（现 Echo Hot Reload）把主操作区（运行服务 / 编译更新 / 配置模块 / 自动编译 / 切换引擎 / 查看重载记录）和底部提示 + 重置配置整体移到「热部署模块」长列表**上方**；打开面板即可操作，不再需要滚到页面最下方。

## 0.6.2

修复真实宿主下 fat jar 探测。宿主 `find_files` 按设计跳过 `.gitignore` 里的 `target/`，导致 0.6.1 仍找不到 jar 并回退旧 Maven 命令；现改用包含 ignored 文件的 `exists` 逐个探测由模块 `pom.xml` 推导的 jar 名（`<artifactId>.jar`、`<artifactId>-<version>.jar`、`finalName`）。

## 0.6.1

`debug` 引擎启动不再走 `mvn spring-boot:run`（大工程 classpath 展开进 java 命令行会超 Windows 32767 上限，报 `CreateProcess error=206`），改为宿主调 `java -jar` 直接启动已打好的 Spring Boot fat jar，JDWP 直接挂到这个 java 进程；首次使用或改依赖后在右上角选 `Debug: 打包 Fat Jar（首次/改依赖后运行一次）` 打包一次即可。

## 0.6.0

新增 `debug` 引擎（要求 OpenIDEA `^1.23`）：类重定义交给调试器 java-debug，插件订阅宿主 `java-classes-redefined` 事件（`{session, config, classes, error}`），把本次成功重定义的会话与类写入 `.echo-agent/refresh-request.json`；Echo Agent 以 `mode=refresh-only` 随服务启动，只轮询该请求并调用 Spring Cloud 的 `ContextRefresher.refresh()`（缺失时退回 `RefreshScope.refreshAll()` / `ConfigurationPropertiesRebinder.rebind()`），不再扫描 class、不重复 `redefineClasses`，因此不丢调试断点。重载失败（`error` 非空）只报错不刷新；切换引擎选择里新增「Debug 宿主热更新」。

## 0.5.13

修复 hotswap 引擎点「运行服务」报 `not found: no owned run configuration with this id`：运行配置的程序从 `mvn`/`java` 改为 `hotswap-java`（可选能力 `process:hotswap-java`，授权绑定 JBR 的 `java.exe`），由 JBR 直接启动项目；Maven 模式用新设置 `hotswapMavenHome`（Maven 安装目录绝对路径）以 JBR 直接运行 Maven 启动器，不再生成 `.hotswap-agent/mvn-hotswap.cmd`，Maven 与其 fork 出的 Spring Boot 进程都具备增强类重定义能力。

## 0.5.12

修复 hotswap 引擎多模块初始化误报「模块路径不能包含分号或逗号」：原先先把各模块 classes 目录用 `,` 拼成 `extraClasspath` 再检查是否含逗号，两个及以上模块必然失败；现在逐个检查路径本身后再拼接。

## 0.5.11

修复引擎选择在 OpenIDEA 缓存旧设置架构时卡死：旧缓存里 `engine` 默认值是 `echo`，没配 `echoAgentJar` 时初始化失败。现在选择顺序为「设置里选的引擎（已配好就用它）→ hotswap（已配 `hotswapJbr`）→ echo（已配 `echoAgentJar`）→ jrebel（已配 `agentLibrary`）」，所选引擎暂不可用会自动改用已配置的引擎；全部不可用才报错并常驻显示在面板。（0.8.0 起 echo 默认使用内嵌 Agent，不再依赖手填 `echoAgentJar`。）

## 0.5.10

修复点击「初始化项目」看似无响应：`engine` 默认留空＝自动选择，所有控制台操作的成功/失败结果常驻显示在面板状态条下方的提示框中，直到下一次成功操作。

## 0.5.9

新增 `hotswap` 引擎：在 Run 配置里用 JBR 17 + HotSwapAgent 2.0.5 启动服务，`-XX:+AllowEnhancedClassRedefinition -XX:HotswapAgent=external -javaagent:<jar>=propertiesFilePath=...`，插件把启用模块的 `target/classes` 写到 `.hotswap-agent/hotswap-agent.properties` 的 `extraClasspath`（排在应用类路径之前）并开启 `autoHotswap=true`；类编完即自动重定义，无需 JRebel 授权。`maven-boot` 模式会生成 `.hotswap-agent/mvn-hotswap.cmd` 切换 `JAVA_HOME` 后调用 `mvn`，确保 Maven 与其 fork 出的 Spring Boot JVM 都跑在 JBR 上。「查看重载记录」对 hotswap 引擎读取 `.hotswap-agent/hotswap-agent.log` 末尾。

## 0.5.8

修掉 javac 路线的三个致命 bug（classpath 生成、拼接、argfile 引号），实测 3 个 Controller 2.38 s 编完；classpath 只算一次（启动模块 -am），全项目共用。

## 0.5.7

`.java` 改动改走 `javac` 文件级增量编译（实测 1.32 s），不再每次启动 Maven；资源文件与任何一步失败仍回退 Maven 全量兜底。

## 0.5.6

自动编译加 `-T 1C`，52 模块 reactor 从 11.2 s 降到 5.9 s。`-am` 保留，否则公共模块改动不会传导到下游 `target/classes`，热替换不触发。

## 0.5.5

插件从 `src/main/resources/application*.yaml` 认出全部 Spring profile，早期版本会把 `application.yaml` 里的 `spring.profiles.active` 注入启动参数；0.7.0 起默认跟随 Maven 面板，不再从应用配置猜测。

更早的 0.2.0–0.4.5 实现记录保留在 [历史说明](docs/LEGACY_GUIDE.md)。
