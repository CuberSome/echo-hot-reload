# Echo Hot Reload 0.21.1 预览版

Echo Hot Reload 是 OpenIDEA 的 Java 热更新插件：支持 Debug 宿主类重定义 + Echo Agent 刷新 Spring、Echo Agent 独立方法体重载、HotSwapAgent（JBR 17）与可选的旧版 JRebel 集成。插件不附带、下载或激活 JRebel，也不联网下载 Agent。

> 预览版安装包未签名；真实 OpenIDEA 会话中的完整安装与联调未在当前版本上实测，已完成的自动化与构建证据见 [VERIFICATION.md](VERIFICATION.md)。插件 ID 保留原 `local.jrebel-integration`，品牌与版本统一为 Echo Hot Reload 0.21.1。

启动性能优化（0.21.1）：Debug Maven 项目缺少 `.echo-agent/deps.cp` 或缓存指纹（启动模块/POM 链/profile/JDK/配置）变化时，点「运行服务」立即返回并在后台通过宿主运行配置生成启动模块 runtime 依赖（`-pl <启动模块> -am compile dependency:build-classpath`，只采用启动模块输出），同一项目重复点击合并，完成后只自动启动一次；失败清除忙态，可重试或改用显式外部 JAR。主类可确定的 Debug 启动统一使用静态 `java` 配置 + 稳定 `@<项目>/.echo-agent/runtime.argfile`（JVM/Agent 参数、classpath、主类与程序参数都在 argfile 中），依赖生成后首次启动即生效；有效 Exploded 缓存存在时绝不触发 `package`，外部手选 JAR 保持原 `-jar` 启动。classpath 以启动模块真实 runtime 传递依赖为准，仅把依赖链命中的本地模块 classes 替换对应 artifact jar，排除无关模块。快速编译改为后台 `javac` 运行配置（稳定 `.echo-agent/javac.argfile`），命令/事件回调不再同步执行 Maven/javac，也不全仓扫描；javac 失败只回退一次 Maven 编译。真实临时多模块 Maven 与 `java @argfile` 实测见 `tests/startup-perf-015.ps1` 和 [VERIFICATION.md](VERIFICATION.md)，真实 IDE 安装联调仍未验证。

## 快速开始

1. **安装**：OpenIDEA → **Settings → Plugins → 齿轮菜单 → Install Plugin from Package File…**，选择 `release/echo-hot-reload-0.21.1.oiplugin`。按实际使用方式授予权限（见下方「权限与生成文件」）。
2. **选引擎**：**Settings → Plugins → Echo Hot Reload** 中把「新项目默认引擎」填为 `debug`（推荐，支持宿主类重定义与手动 Spring 刷新）；留空则优先使用 `echo`（Echo Agent 方法体重载，不刷新 Spring）。`echoAgentJar` 留空即可：插件会把构建时内嵌的 Echo Agent 0.21.1 按版本释放到插件数据目录的 `echo-agent-0.21.1.jar` 并使用。
3. **初始化项目**：打开 Java/Spring Boot 项目，在 Echo Hot Reload 工具窗口点「初始化项目」（或 Tools → 运行服务），确认模块与启动方式。Debug 引擎需要 fat jar：首次使用或改依赖后运行 Run 配置 `Echo Hot Reload: 打包 Fat Jar（首次/改依赖后运行一次）`。
4. **启动服务**：在右上角选择 `Echo Hot Reload: Debug（宿主重定义 + Spring 刷新）` 以调试模式启动；修改源码后编译（默认停止修改 1.2 秒自动保存并编译，手动点「编译更新」立即执行）。宿主调试器重定义已变更的类，插件只记录“仅 JVM 已更新”，需手动刷新 Spring。
5. **查看与刷新**：面板顶部显示生效状态与最近重载记录，点「刷新状态」可轻量重读 `.echo-agent/status.json`；RunStarted/Exited 与状态文件变化也会自动刷新面板视图。**Tools → 查看重载记录**查看详情。类重定义后不会自动写刷新请求，点面板上的「刷新 Spring（当前 Agent）」或执行同名命令手动刷新。旧版 refresh-only Agent 缺少回执字段时禁止发送请求：面板仅显示「Agent 版本过旧」与「使用内置 Agent」动作，UUID 与原始错误收进详情；点击后仅为当前项目持久化优先内置选项，不改写原 `echoAgentJar` 手选路径，并提供「恢复原设置」动作；需完全重载插件并重启服务，不会自动重启，保存失败会如实报错。

右上角 mainToolbar 三个按钮（运行服务 / 编译更新 / 自动编译）随真实状态实时切换包内 16×16 SVG 图标与 title，无需打开面板：运行按「绿底白三角（未运行）→ 琥珀沙漏（启动中）→ 绿色脉冲线（运行中，不暗示停止）」切换；编译按「蓝底白锤（空闲）→ 琥珀沙漏（编译中）→ 绿勾（成功）/红叹号（失败，点击可再编译）」切换；自动编译按「紫底白闪电（开启）/灰色斜杠闪电（暂停）」切换。插件通过 `host::set_context` 只向当前命令/事件所属窗口写入 `plugin.local.jrebel-integration.run-state` / `compile-state` / `auto-enabled`，mainToolbar 使用互斥 `when` 切换到各自静态图标命令；原命令 ID `run` / `compile` / `auto-toggle` 与快捷键保留，状态变体命令标记 `hidden` 且复用原 handler，不污染命令面板。`on-startup-finished` 激活时无具体窗口归属，全局状态与上下文保持中性（不广播任何项目状态），窗口渲染/命令/事件时再发布该项目状态；未初始化或类型未知时用互斥兜底（自动编译显示未知态，不误报关闭）。`set-context` 不需要额外权限，也不改变运行语义与安全限制。

多项目隔离（0.8.6）：配置、自动编译、重载记录与内置 Agent 偏好都按完整规范化项目根隔离（Windows 盘符/UNC 大小写、斜杠、`\\?\` 前缀与 `.` 段归一；旧版键自动兼容读取；超长路径用 128 位哈希键避免宿主 256 字节键上限与同名目录碰撞）。运行/编译/打包事件按所属项目与跟踪 id 归属，窗口切换到其他项目后迟到事件不会把旧项目状态写进新项目；定时器按项目 id 路由且不会在错误窗口触发重定义命令；项目关闭时清理该项目的瞬态请求/忙碌 id 并保留开关与编译历史。旧存储缺少当前实例确认标记的持久化运行/编译 id 显示为「上次状态未确认」，不冒充运行中，也不会自动解锁，需点面板「重新同步」或用新的宿主事件接管。

顶部按钮点击后图标立即切换，并通过原生状态栏、面板刷新和必要短通知给出真实状态：运行/编译区分「已请求 → 进行中 → 完成/失败」，快速双击不会重复启动服务或并发编译；宿主拒绝启动时清除请求占位并回落可重试；其他 Run 配置的启动/退出不会误清本插件跟踪的编译、运行或打包状态。稳定运行不显示转圈忙碌，面板仅在准备启动（请求/打包）与编译中显示忙态，并消除重复的运行提示。启动恢复、开关切换、运行/编译始末失败、重置与手动重新同步都统一更新上下文与状态栏，自动开关在其他动作期间持续可见。状态栏紧凑显示真实自动开关、当前动作与上次编译耗时或「编译失败」，完整时间、上次成功时间与运行/编译详情放进 tooltip；普通成功编译/打包只更新状态栏、tooltip 与面板提示，不连续弹成功通知。自动编译每次切换都立即在状态栏显示真实「自动开/关」，面板按钮同步开关并避免重复弹窗。

`pending_run` / `compile_requested` 等请求占位持久化保存，插件实例在运行中被回收后可由后续 `RunStarted` 找回编译 id 并正常结算；若运行/编译事件在插件重载期间丢失导致无法向宿主确认当前是否仍在执行，本版**不会猜测性自动解锁**。面板提供手动「重新同步」入口：仅清除本地卡住的请求占位/忙态并重读状态文件，不调用 `stop_run`、不终止任何正在运行的进程，也不清除开关与既有编译结果；面板原有「刷新状态」仍只重读状态并保留已有提示。面板按钮支持键盘 Enter/Space 激活、hover、active、focus-visible 与忙态（禁用或 `aria-busy` + 处理中反馈），自动编译按钮点击后立即显示忙态，仅使用主题变量并兼容 `prefers-reduced-motion`。

手填 `echoAgentJar` 始终优先，但必须填**新版** JAR 的绝对路径（例如 `release/echo-agent-0.21.1.jar` 复制后的绝对路径）；插件不会自动加载项目 `.echo-agent/` 里的 JAR，也不会自动回落到旧的无版本 `echo-agent.jar`。若曾对当前项目点过「使用内置 Agent」，则仅该项目优先内置 Agent，原手选路径保留，可用「恢复原设置」撤销。

失败恢复与状态（0.8.8）：结构变化（新增/删除字段、方法或签名变化）被 JVM 拒绝时，Agent 明确提示需要重启服务并保留旧方法体；恢复为兼容的方法体后可继续热更新并清除待重启状态。同一次扫描中既有成功类又有失败类、或仍有未解决失败时，状态显示为 `partial_reload`，面板显示「部分成功：部分类已热更新，其余需修复或重启」，不会在后续无关类成功时冒充「全部成功」；失败类修复后恢复为 `reloaded`/「全部成功」。状态文件写入在 Windows 外部读取短暂占用时自动重试，不改用过期回执。Spring 刷新失败保留 `refresh_failed` 回执与具体原因，面板显示刷新失败。仓内回归脚本 `tests/run-regression.ps1` 可重跑同进程 100 次方法体更新、中途结构变更与恢复、同批好坏类、双项目隔离、Spring 成功/失败回执与工具栏条件组合。

编译可靠性（0.8.8）：按已配置且实际参与根 POM Maven reactor 的模块识别“实际存在 Java 源文件但 `classes` 目录不存在或没有任何 class 文件”的异常（空聚合模块、仅资源模块不误报，被父 POM 注释掉而未参与 reactor 的模块不参与诊断），在初始化、手动检测、编译失败或相关输出异常、以及保存相关模块时触发检查；面板显示异常模块、目标目录与简短原因，提供「检查编译产物」与「一键修复」。javac 退出 0 也会核对目标 class 是否存在，缺失时禁止假报成功、禁止交接宿主重定义。修复沿用项目 Maven、profile 与模块参数并串行执行，不执行全局 clean、不删除用户文件；仅对异常模块的 `target/maven-status/maven-compiler-plugin/compile/default-compile/{inputFiles,createdFiles}.lst` 做备份（`.echo-repair-backup`）并清空以失效增量状态，编译后复检 class 是否恢复，失败时恢复原增量状态并可重试；修复期间复用项目忙态阻止重复点击，期间保存的改动合并为后续编译，不影响自动开关与多项目隔离。诊断只记录事实与原因，不猜测或归因未知删除者。

Debug JAR 启动校验（0.8.9）：当 `debug` 引擎走 Maven 且 `-jar` 指向项目内已配置模块的 `target/*.jar`（或 `maven-boot` 自动定位的 fat jar）时，插件面板「运行服务」与右上角运行按钮会在目标 JAR 缺失（或已过期）时先串行执行 `package`；打包命令沿用 `compile` 的模块选择、Maven profile 与其它参数，移除 `-T/--threads` 等并行标志，把 `compile` 目标替换为 `package`（没有 `compile` 目标时在末尾追加 `package`，不覆盖末尾参数）；默认编译参数也不再带 `-T 1C`，统一串行构建。本地启动准备 `package` 时，若参数包含默认的 `-DskipTests` 或 `-DskipTests=true`，且未显式设置 `maven.test.skip`、没有明确测试意图（如 `-DskipTests=false`、`-Dmaven.test.skip=false`、`-Dtest=...`），会自动补 `-Dmaven.test.skip=true` 跳过测试源码编译，同时保留原参数与明确测试意图；这针对 OA 实测 `InspectionLookupQueryTest` 引用不存在方法导致测试编译失败、`package` 失败的问题，补参数后无需修改项目测试代码即可完成打包与启动 JAR 校验。首次无 JAR 时，`debug` 启动路径按 POM 推导或规范化项目内 `-jar` 相对路径，与打包后校验的目标保持完全一致。打包退出 0 后只按项目根用 `exists/stat` 核实真实目标文件存在才启动一次服务，不读取大 JAR 内容（SDK 单次读取上限 16 MiB）；打包失败或目标缺失时提示按项目根解析后的准确路径并可重试。外部手选 JAR（项目外绝对路径或非模块 `target` 产物）不替换、不自动打包；普通「编译更新」不强制打包。宿主 Run 面板/绿色调试按钮直接启动缓存配置时不经过插件 `run` 命令，插件无法在宿主启动进程前拦截，这类入口仍需目标 JAR 已存在（或先手动运行打包配置）。

同名迁包残留修复（0.8.10，0.8.11 修正 Windows 大小写误报）：同一源码路径的 `package` 声明迁到新包后，`target/classes` 可能同时保留旧目录路径 class 与新声明路径 class，Spring 扫描时因同名 Bean 冲突失败。插件以源码 `package` 声明为准校验 fast javac 产物、诊断 class 路径与缺 class，并在保存相关模块/手动检查/Echo 面板运行与打包前检查确认残留；忽略注释中的 `package`、合法同名类、生成源码、内部类与无包源码，无法确认时不报不删，保存检查仅限相关模块不全仓扫描。命中时在面板明确异常模块、旧产物路径与新声明路径，并拦截宿主类重定义与打包。一键修复会先弹窗确认，准确提示选中模块的 `target` 目录会被清空、仅将旧 class 字节备份到项目 `.echo-agent/repair-backup/*.hex`；`repair-clean` 基础配置只保留 profile/跳过测试等无副作用参数，绝不含 `clean` 或其他生命周期目标，宿主直接运行不会清理。确认后仅动态追加经过严格校验的 `-pl <本次确认迁包模块> clean`（拒绝空路径、根模块、越界、聚合模块、排除/通配符、`-am/-amd` 及非本次模块；混合问题只 clean 确认的迁包模块，无可靠范围则拒绝）；清理成功后单独启动普通修复 `-pl <全部异常模块> -am compile`（按项目配置也可为 `package`）重建含依赖，绝不做全局 clean、不删除源码，复检通过后重打启动 JAR，失败不误报并可重试。

Windows 大小写误报修复（0.8.11）：Windows 磁盘按大小写不敏感解析路径，package 仅改变大小写（如 `jjv3` → `jjV3`）时旧拼写的 `exists` 会命中同一个新 class。诊断现在按平台比较产物槽位，盘符/UNC 路径下仅 ASCII 大小写不同的路径不再算残留，也不会误触发清理；真正的跨包残留和区分大小写文件系统上的残留仍会拦截。

结构变更自动检测与快速重启（0.8.12）：编译前后解析本次改动 Java 源码对应的 class ABI（主类、嵌套/局部类），只比较字段/方法签名、修饰符、父类/接口与结构属性，忽略方法体 `Code`、`BootstrapMethods`、`MethodParameters` 与合成成员（lambda 方法、`$assertionsDisabled` 等），只改方法体继续热更新。检测到结构变更（新增/删除字段或方法、签名/修饰符/父类/接口/注解变化、新增类）或 `src/main/resources` 资源（Mapper XML/配置）变更时跳过热更新并自动快速重启：受管服务运行中时停止旧服务，Debug 项目内 JAR 模式先重打 JAR 再自动启动，新进程启动后确认生效；未跟踪到实例但 Agent 状态显示 JVM 仍存活时提示手动停止重启。宿主 `java-classes-redefined` 失败、`debug.reloadChangedClasses` 命令失败或 reload 模式 Echo Agent 报告真正的 Java 结构变更 `restart_required`/`pending_restart` 时同样自动降级重启，同一编译不重复触发；refresh-only 手动 Spring/XML 刷新回执（包括旧 Agent 残留 `pending_restart`、复杂 XML 或失败）不触发自动停服，只在面板提示手动重启。启动服务时核对实际 JAR 是否落后于最近一次成功编译并提示旧 JAR。

性能专项（0.11.0）与 refresh-only 纠偏（0.21.1）：SDK/WIT 的 `file-saved` / `document-changed` / `files-changed` 事件没有手动/自动来源字段，无法区分手动保存；因此所有自动内容变更统一使用 **1200ms 末次防抖**（通过宿主 `schedule` 定时器，同一项目再次变更覆盖旧定时器，不在事件回调中 sleep 或轮询编辑器），同内容保存回声与重复内容按指纹忽略，手动「编译更新」仍立即执行。编译（Maven）开始时记录在途源码/资源快照，编译期间新保存的改动留在待编译集合中，本次成功后合并为一次后续编译，失败时恢复在途待编译文件以支持重试；多项目按定时器 id 与窗口归属隔离。仅 `debug` 引擎且检测到新版 `refresh-only` Agent 时，若本次只改了 MyBatis `<mapper>` XML，则不再一律自动重启，改为提示手动执行「刷新 Spring（当前 Agent）」由真实 `MyBatisXmlReloader` 重载（不自动发送刷新请求，未收到成功回执前不视为已生效；本地文件 Mapper XML 首次刷新也会直接重载，支持标准 MyBatis-Spring `file [绝对路径]` 与 `file:` URL；jar/classpath 等不可热更 XML 存在本身不视为修改，只单列 `skipped` 计数并清楚提示，不置 `pending_restart`、不触发自动停服；显式修改含 `cache`/`cache-ref` 的复杂映射会回执 `restart_required`，面板提示手动重启而非自动停服）。分段时间证据只记录毫秒数不记录内容：状态栏 tooltip/重载记录显示变更到编译、编译、交接到重定义事件；Agent `status.json` 增加 `refresh_ms` / `spring_ms` / `xml_ms`，重载记录显示 Spring/MyBatis XML 刷新耗时。

## 兼容条件

- manifest 声明 `engines.openidea = "^1.23"`，需要支持 **OpenIDEA Plugin API 1.23** 的宿主（`java-classes-redefined` 事件、`set-context`/`hidden` 命令等接口）。不再支持旧的 `^1.7` / `^1.9` 宿主。
- 插件 WASM 目标为 `wasm32-wasip2`（Rust edition 2024）。
- 仓库不含 OpenIDEA 本体；真实宿主版本行为以宿主文档与 [VERIFICATION.md](VERIFICATION.md) 实测记录为准。

## 引擎与限制

| 引擎 | 前提与行为 | 限制 |
| --- | --- | --- |
| `debug` | 推荐。宿主 java-debug 在调试会话中重定义方法体；插件订阅 `java-classes-redefined` 记录结果，由用户通过「刷新 Spring（当前 Agent）」通知 refresh-only Echo Agent 刷新 Spring | 必须用调试模式启动；需要可用的 fat jar（`java -jar`）；插件运行按钮会为缺失的项目内 Maven 目标先打包，宿主直接启动缓存配置不经过插件拦截；只支持方法体级重定义，新增方法/字段/签名变化等结构变更需重启服务；SDK 暂无可靠宿主 session 到 JVM 映射，重定义事件一律不自动写刷新请求 |
| `echo` | 使用内嵌 Echo Agent 0.21.1 扫描 `target/classes` 并调用 `redefineClasses` 重载方法体，合并同批结果并区分部分/全部成功 | 只支持方法体级重定义，结构变更由插件自动重启服务；恢复兼容方法体后可继续热更新；不刷新 Spring（刷新请用 `debug` 引擎） |
| `hotswap` | JBR 17（带 DCEVM 增强类重定义）+ HotSwapAgent 2.x，需配置 `hotswapJbr`（可选 `hotswapJar`、`hotswapMavenHome`） | 需自备 JBR 17 与 HotSwapAgent；切换引擎或模块范围后需重启服务 |
| `jrebel` | 可选旧引擎，需配置 `agentLibrary` 指向本机已授权的 JRebel `.jar` 或 native 库 | 需自备 JRebel 安装与授权；插件不附带、下载或激活 JRebel |

Spring Profile 默认 `profile_mode=auto`，跟随 Maven 面板勾选；`manual` 模式可手动指定单个名称；`jvm_args` 中的 `-Dspring.profiles.active=` 优先级最高。修改启动方式、引擎或参数后，需完全重载 Echo Hot Reload 插件（或重启 OpenIDEA）刷新宿主缓存的运行配置；仅改模块映射则重启服务即可。

## 手动 Spring 刷新

仅 `debug` 引擎使用「刷新 Spring（当前 Agent）」命令与面板按钮：

1. 服务必须由 Debug 配置启动，Echo Agent 以 `refresh-only` 模式运行，并在项目 `.echo-agent/status.json` 中记录非空 Agent UUID。宿主类重定义事件只记录“仅 JVM 已更新”并提供手动刷新入口，不自动写请求；即使 `status.host_session` 与事件 session 相同也不自动授权。
2. 命令只把请求写入项目 `.echo-agent/refresh-request.json`，目标 Agent UUID 取自当前 `status.json`，不从宿主调试 session 推导；Agent 校验目标 UUID 与严格递增的 `seq`，不把请求里的 session 持久化为绑定，重复或旧请求不会覆盖新回执。
3. 刷新结果写入 `.echo-agent/status.json`，并在面板「Spring 刷新」与「查看重载记录」中显示。未发现 Spring 上下文时状态为 `refresh_skipped`；执行失败为 `refresh_failed` 并展示原因；不可热更的 jar/classpath XML 资源只计 `skipped`、不因存在而视为修改，也不会报成功；显式修改含 `cache`/`cache-ref` 的复杂映射时为 `restart_required`，面板提示手动重启服务且不自动停服。
4. 无 Agent、Agent 已停止、状态文件无效或不是 `refresh-only` 模式时命令直接报错，不会伪造成功。

## 权限与生成文件

| 权限 | 用途 |
| --- | --- |
| `project.read` / `project.write` | 识别模块与配置；读写 `.echo-agent/agent.properties`、`status.json`、`refresh-request.json`、`.hotswap-agent/*`，以及旧引擎所需的 `rebel.xml` 和备份 |
| `storage` | 保存各项目配置、自动编译状态、最近重载记录与界面反馈 |
| `events` | 订阅文档/保存/文件变更与 `java-classes-redefined` 事件 |
| `editor.read` | 判断是否已停止编辑 |
| `ide.commands` | 自动编译前调用 Save All |
| 可选 `build.read` | 读取项目绑定的 JDK 与 Maven 模块信息；未授权时回落到 PATH / POM 扫描 |
| 可选 `process:java` / `process:mvn` / `process:gradle` / `process:hotswap-java` | 检查 Agent、启动服务、执行编译或 HotSwap 启动；按实际使用方式授权 |

插件没有声明网络访问权限。生成的 `.echo-agent/`、`.hotswap-agent/` 与 `rebel.xml` 可能包含本机绝对路径，提交项目代码前请检查是否应加入版本控制。

旧版 `rebel.xml` 被覆盖前会写入同目录 `.jrebel-backup` 单备份。插件不会删除用户的 `rebel.xml` 或备份。

## 升级与回退

- 插件 ID 保持 `local.jrebel-integration`，升级后已有项目配置、设置与自动编译状态继续使用；旧项目配置可经「迁移到 Debug 引擎」命令切换。
- 0.21.1 安装包为 `release/echo-hot-reload-0.21.1.oiplugin`，独立 Agent 为 `release/echo-agent-0.21.1.jar`。插件数据目录只按版本使用 `echo-agent-0.21.1.jar`；旧的无版本文件不会被自动选中。旧版本 `.oiplugin` 与 `echo-agent-*.jar` 保留为历史产物。
- 构建脚本不再删除历史 `.oiplugin`，也不覆盖 `release/echo-agent.jar`；旧产物 `release/echo-jrebel-0.7.0.oiplugin` 与 `release/echo-agent.jar` 原样保留。需要回退时安装旧 `.oiplugin` 即可。
- 手填的 `echoAgentJar` 在升级后仍优先使用；若它指向旧 JAR，请改填新版绝对路径，或清空以使用内嵌 0.21.1 Agent；也可在当前项目面板点「使用内置 Agent」仅对该项目切换（原手选路径保留，可恢复）。
- 完整历史记录见 [CHANGELOG.md](CHANGELOG.md)；更早版本说明见 [历史说明](docs/LEGACY_GUIDE.md)。

## 故障说明

- **Agent 未加载 / 提示找不到 JAR**：确认使用 0.21.1 安装包；清空 `echoAgentJar` 让插件释放内嵌 `echo-agent-0.21.1.jar`，或手填新版绝对路径。不要填写项目内或旧版 JAR。若释放失败，检查插件数据目录写权限。
- **Debug 提示目标 JAR 不存在**：先看 Run 输出中的 Maven 错误；修复后再次点面板「运行服务」或右上角运行按钮会重新打包并校验准确路径。若从宿主 Run 面板直接启动，插件无法拦截该入口，请先运行 `Echo Hot Reload: 打包 Fat Jar` 配置或改用插件运行按钮。
- **运行/编译按钮一直显示忙态或状态过期**：多为插件重载期间错过事件或宿主未发出结算事件。打开面板点「重新同步」只清除本地卡住的请求占位并重读状态，不会终止仍在运行的服务或编译；若 Run 窗口仍有任务，请在 Run 窗口手动确认。
- **启动配置仍是旧命令**：修改引擎、启动方式或参数后完全重载插件或重启 OpenIDEA；仅改模块范围重启服务即可。
- **类重定义失败或提示需要重启**：新增方法/字段、类结构变化、obsolete method 等 JVM 不支持的方法体之外变更，需要重启服务。
- **Debug 启动了但 Spring 没刷新**：这是预期行为——宿主类重定义只更新 JVM，不会自动写刷新请求。确认引擎是 `debug`、`.echo-agent/status.json` 为 `refresh-only` 且 UUID 有效，点击「刷新 Spring（当前 Agent）」并查看重载记录中的回执。缺少 `ContextRefresher`/`RefreshScope`/`ConfigurationPropertiesRebinder` 时只能刷新 JVM 类，需重启服务。
- **Mapper XML 热刷新范围**：`MyBatisXmlReloader` 仅重载本机文件形式的 Mapper XML（标准 MyBatis-Spring `file [绝对路径]` 或 `file:` URL），按资源归属清理旧映射并保留其他 namespace 的同名 statement；无效 XML 回执 `refresh_failed` 并保留旧 SQL，修正后可重试；jar/classpath 等非本地 XML 存在本身不视为修改，只单列 `skipped` 计数并清楚提示，不置 `pending_restart` 也不触发自动停服；显式修改含 `cache`/`cache-ref` 的复杂映射回执 `restart_required`，面板提示手动重启服务，不会静默跳过或误报成功。
- **`CreateProcess error=206`**：不要用会展开超长 classpath 的启动方式；Debug 引擎使用 fat jar，或精简 JVM 参数、改用 `java -jar`。
- **旧版 JRebel 相关报错**：确认 `agentLibrary` 指向本机已授权 JRebel 的 `.jar`/native 库且与运行 JDK 架构匹配；插件不负责激活或提供许可证。

## 在 Windows 上构建

需要支持 Rust edition 2024 的稳定版 Rust、JDK 9+（构建 Agent 使用 `--release 8`）以及 `wasm32-wasip2` 目标：

```powershell
rustup target add wasm32-wasip2
.\build.ps1
```

脚本会构建 `agent/dist/echo-agent.jar`、运行 Rust 测试、构建 `dist/plugin.wasm` 与 `dist/echo-agent.jar`，并生成：

```text
release/echo-hot-reload-0.21.1.oiplugin
release/echo-agent-0.21.1.jar
```

历史产物（如 `release/echo-jrebel-0.7.0.oiplugin`、`release/echo-agent.jar`）保持不变。仓内回归脚本 `tests/run-regression.ps1` 可指定 `-Jar <绝对路径>` 对构建产物复跑真实 JVM 场景（默认 100 次方法体更新，可加 `-SkipTwoProject`/`-SkipSpring`/`-SkipToolbar`）。Java 桩测试需另行编译并运行 `agent/src/test/java/dev/echo/agent/EchoAgentReliabilityTest.java`，记录见 [VERIFICATION.md](VERIFICATION.md)。

## 项目状态与发布

这是处于开发阶段的非官方集成插件。随附 OpenIDEA SDK 的许可证保留在 `vendor/openidea-plugin/LICENSE` 中，打包副本为 `dist/OPENIDEA-SDK-LICENSE`。发布到社区市场前仍需确定发布者 ID、规划插件 ID 迁移、添加开源许可证、签名安装包并创建 Release。
