# bench011：Echo Agent 独立真实性能基准

本目录只包含基准脚本与夹具；运行输出写入 `target/bench011/`，不修改产品代码，也不接触真实 IDE、外部服务、数据库或业务项目。

## 复跑

```powershell
pwsh -NoProfile -File tests\bench011\run-bench011.ps1 -Jar <任意最终包 jar 路径> -Rounds 3
```

- `-Jar`：任意 Echo Agent 包 jar 路径（默认 `release\echo-agent-0.11.1.jar`）；脚本记录实际路径、大小与 SHA-256。
- `-Rounds`：轮数，至少 2，默认 3。
- 结果文件：`target\bench011\result.json`；摘要：`target\bench011\summary.md`；不含本机路径的中文报告：`target\bench011\report.md`；每轮日志与临时夹具：`target\bench011\work\`。
- 脚本结束会停止自己启动的临时 Java 主进程与 JDI 驱动进程，并在结果 `cleanup` 中记录退出状态。

## 覆盖内容

- 独立临时 Java 子进程，Spring Boot 2.7.18 + MyBatis 3.5.16 + MyBatis-Spring 2.1.2 + H2 2.1.214，JDK 17；HTTP 仅监听 `127.0.0.1` 随机端口，JDWP 也仅绑定 `127.0.0.1:0`。
- 方法体重载：使用 debug JDI `VirtualMachine.redefineClasses`（结果中明确标记为 `debug-jdi`，不是 Echo Agent 扫描重载）；每轮通过实际 HTTP `/method` 请求验证同 PID 前后值变化。
- 两类 MyBatis XML 资源：`BenchMapper.xml` 通过 MyBatis-Spring `FileSystemResource`/`mapperLocations` 加载（资源串为 `file [绝对路径]`），`BenchUrlMapper.xml` 通过 MyBatis `<mapper url="file:///...">` 加载（资源串为 `file:` URL）。脚本先验证两类资源形式，再验证首次修改探测、每轮同时修改两个 XML 后实际 HTTP `/xml` 查询值变化、以及 `SqlSessionFactory`/`Configuration`/PID 身份未变。
- 无效 XML 保留与恢复：写入残缺 Mapper XML 后 refresh 必须回执 `refresh_failed` 且 HTTP 查询保留旧值；恢复有效 XML 后再 refresh 必须重载成功并返回新值，同时保持 PID/factory/config 身份不变。
- 记录阶段：源码保存写入、Mapper XML 保存写入（两类路径）、javac、JDI 挂起/重定义/恢复、重定义命令到结果、HTTP 请求可见、refresh 请求写入、refresh 请求到回执、回执到 HTTP 可见、Agent `refresh_ms`/`spring_ms`/`xml_ms` 等；不经过真实 IDE，因此 IDE 触发/编译链路与单独的纯 XML 解析耗时等在 `unmeasured` 中标明未测量。

## 0.11.0 纠偏验证

0.10.4 曾记录首次 XML 修改被 mtime 基线跳过、重复 `Mapped Statements` 冲突及 `file [绝对路径]` 被过滤三个缺陷；0.11.0 纠偏后 `MyBatisXmlReloader` 按内容哈希、资源归属与 StrictMap 别名清理重载，并支持两类路径。用最终包内 Agent jar 运行本脚本应得到 `status=passed`，详见 `target/bench011/report.md`。
