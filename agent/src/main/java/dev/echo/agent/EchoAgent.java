package dev.echo.agent;

import java.io.IOException;
import java.io.Reader;
import java.lang.instrument.ClassDefinition;
import java.lang.instrument.Instrumentation;
import java.nio.channels.FileChannel;
import java.nio.channels.FileLock;
import java.nio.file.*;
import java.nio.file.attribute.BasicFileAttributes;
import java.nio.charset.StandardCharsets;
import java.security.MessageDigest;
import java.time.Instant;
import java.util.*;
import java.util.stream.Stream;

/** Method-body reload on an ordinary JVM. No framework or structural reload. */
public final class EchoAgent implements Runnable {
    private final Instrumentation instrumentation;
    private final List<Path> roots = new ArrayList<>();
    private final Map<Path, Stamp> files = new HashMap<>();
    private final Map<String, String> failures = new LinkedHashMap<>();
    private final Set<String> restartClasses = new HashSet<>();
    /** WatchService 定向监听已变更 class；不可用或溢出时回退原有扫描。 */
    private WatchService watchService;
    private final Map<WatchKey, WatchedDir> watchedKeys = new HashMap<>();
    private final Map<Path, WatchKey> watchedDirs = new HashMap<>();
    private final Map<Path, Path> dirtyClasses = new LinkedHashMap<>();
    private final Map<Path, Integer> dirtyRetries = new HashMap<>();
    /** 新文件 Spring 组件注册的重试队列；仅缓存真正新增的组件文件，不扫描或注册旧类。 */
    private final Map<Path, SpringRegistration> pendingSpringRegistrations = new LinkedHashMap<>();
    private static final String[] SPRING_COMPONENT_ANNOTATIONS = {
        "org/springframework/stereotype/Component",
        "org/springframework/stereotype/Service",
        "org/springframework/stereotype/Controller",
        "org/springframework/stereotype/Repository",
        "org/springframework/web/bind/annotation/RestController",
        "org/springframework/configuration/annotation/Configuration"
    };
    private static final int MAX_SPRING_REGISTRATION_ATTEMPTS = 20;
    private boolean watchAvailable;
    private final Path status;
    private final FileChannel lockChannel;
    private final FileLock lock;
    private final String session = UUID.randomUUID().toString();
    /**
     * refresh-only：不扫描 class 输出、不调用 redefineClasses，只轮询插件写入的刷新请求并刷新 Spring。
     * 类重定义由 OpenIDEA 调试器的 java-debug 完成，避免二次重定义丢断点。
     */
    private final boolean refreshOnly;
    private String lastRefreshRequest;
    /** 已处理或已忽略的最大请求序号；refresh-only 启动时把残留请求的序号也纳入基线。 */
    private long lastRequestSeq;
    /** 最近一次匹配本 Agent 的刷新请求回执标识；reload 模式扫描类后仍保留，避免旧回执被覆盖。 */
    private volatile String receiptTarget = "";
    private volatile long receiptSeq;
    private long lastReload;
    private long reloaded;
    /** 最近一次刷新请求的分段耗时（毫秒，仅数值，不含业务内容）。 */
    private volatile long lastRefreshMs, lastSpringMs, lastXmlMs;
    private boolean initialized;
    private volatile boolean stopped;

    private EchoAgent(String config, Instrumentation instrumentation) throws Exception {
        if (config == null || config.trim().isEmpty()) throw new IllegalArgumentException("Agent requires an absolute UTF-8 properties file path");
        this.instrumentation = instrumentation;
        if (!instrumentation.isRedefineClassesSupported()) throw new IllegalStateException("JVM does not support class redefinition");
        Path configPath = (config.startsWith("file:") ? Paths.get(java.net.URI.create(config)) : Paths.get(config)).toAbsolutePath().normalize();
        Properties p = new Properties();
        try (Reader reader = Files.newBufferedReader(configPath, StandardCharsets.UTF_8)) { p.load(reader); }
        this.refreshOnly = "refresh-only".equalsIgnoreCase(p.getProperty("mode", "reload").trim());
        for (int i = 0; p.containsKey("root." + i); i++) {
            Path root = Paths.get(p.getProperty("root." + i));
            if (!root.isAbsolute()) throw new IllegalArgumentException("Class roots must be absolute");
            root = root.normalize();
            if (!roots.contains(root)) roots.add(root);
        }
        if (!refreshOnly && roots.isEmpty()) throw new IllegalArgumentException("At least one class output root is required");
        status = configPath.resolveSibling("status.json");
        lockChannel = FileChannel.open(configPath.resolveSibling("agent.lock"), StandardOpenOption.CREATE, StandardOpenOption.WRITE);
        FileLock acquired;
        try { acquired = lockChannel.tryLock(); }
        catch (java.nio.channels.OverlappingFileLockException e) {
            lockChannel.close();
            throw new IllegalStateException("LOCK_CONFLICT: another Echo Agent already owns this project; leaving existing status.json untouched and refusing to start", e);
        }
        catch (Exception e) { lockChannel.close(); throw e; }
        if (acquired == null) {
            lockChannel.close();
            throw new IllegalStateException("LOCK_CONFLICT: another Echo Agent already owns this project; leaving existing status.json untouched and refusing to start");
        }
        lock = acquired;
    }

    public static void premain(String config, Instrumentation instrumentation) {
        try {
            // Spring Boot/Framework only populates LiveBeansView.applicationContexts when this property is set.
            if (System.getProperty("spring.liveBeansView.mbeanDomain") == null) {
                System.setProperty("spring.liveBeansView.mbeanDomain", "echo");
            }
            if (System.getProperty("spring.application.admin.enabled") == null) {
                System.setProperty("spring.application.admin.enabled", "true");
            }
            final EchoAgent agent = new EchoAgent(config, instrumentation);
            Runtime.getRuntime().addShutdownHook(new Thread(() -> {
                agent.stopped = true;
                agent.report("stopped", "Application JVM stopped", "");
                try { agent.lock.release(); agent.lockChannel.close(); } catch (IOException ignored) { }
            }, "echo-agent-shutdown"));
            // 两种模式都必须忽略上一 JVM 残留的刷新请求，避免启动即重放；reload 模式随后建立类基线。
            agent.ignoreStaleRefresh();
            if (!agent.refreshOnly) {
                agent.initWatch();
                agent.scan(); // Baseline before main; do not reload every class at startup.
            }
            agent.initialized = true;
            agent.report("ready", agent.refreshOnly
                ? "Refresh-only mode: waiting for host java-classes-redefined refresh requests"
                : "Watching " + agent.roots.size() + " class output directories", "");
            Thread worker = new Thread(agent, "echo-agent-reloader");
            worker.setDaemon(true);
            worker.start();
        } catch (Exception e) {
            // Invalid Agent config must not terminate the application.
            System.err.println("[Echo Agent] START_FAILED: " + e);
        }
    }

    @Override public void run() {
        final long refreshIntervalNanos = 100_000_000L;
        final long watchIntervalNanos = 50_000_000L;
        final long fallbackScanNanos = 5_000_000_000L;
        final long noWatchScanNanos = 500_000_000L;
        long now = System.nanoTime();
        long nextRefreshNanos = now;
        long nextWatchNanos = now;
        long nextScanNanos = now + fallbackScanNanos;
        while (!stopped && !Thread.currentThread().isInterrupted()) {
            try {
                now = System.nanoTime();
                boolean worked = false;
                if (now - nextRefreshNanos >= 0) {
                    nextRefreshNanos = System.nanoTime() + refreshIntervalNanos;
                    pollRefresh();
                    worked = true;
                }
                if (!refreshOnly && now - nextWatchNanos >= 0) {
                    nextWatchNanos = System.nanoTime() + watchIntervalNanos;
                    if (watchAvailable && pollWatch()) worked = true;
                    if (!watchAvailable && nextScanNanos - System.nanoTime() > noWatchScanNanos) {
                        nextScanNanos = System.nanoTime() + noWatchScanNanos;
                    }
                }
                if (!refreshOnly && now - nextScanNanos >= 0) {
                    long interval = watchAvailable ? fallbackScanNanos : noWatchScanNanos;
                    try { scan(); }
                    finally { nextScanNanos = System.nanoTime() + interval; }
                    worked = true;
                }
                if (worked) continue;
                long wake = nextRefreshNanos;
                if (!refreshOnly) {
                    if (nextWatchNanos - wake < 0) wake = nextWatchNanos;
                    if (nextScanNanos - wake < 0) wake = nextScanNanos;
                }
                long remaining = wake - System.nanoTime();
                if (remaining > 0) Thread.sleep(remaining / 1_000_000L, (int) (remaining % 1_000_000L));
            }
            catch (InterruptedException e) { Thread.currentThread().interrupt(); }
            catch (Exception e) { report(refreshOnly ? "refresh_failed" : "error", (refreshOnly ? "Refresh request failed: " : "Directory scan failed: ") + e, refreshOnly ? "spring" : ""); }
        }
    }

    /**
     * 读取插件写入的 refresh-request.json；内容变化才触发一次刷新，相同内容重复投递不会重复刷新。
     * 文件由宿主 project.write 原子替换，读取失败时留到下一轮重试。
     */
    private void pollRefresh() {
        Path request = status.resolveSibling("refresh-request.json");
        String text;
        try {
            if (!Files.isRegularFile(request, LinkOption.NOFOLLOW_LINKS)) return;
            text = new String(Files.readAllBytes(request), StandardCharsets.UTF_8).trim();
        } catch (IOException e) { return; }
        if (text.isEmpty() || text.equals(lastRefreshRequest)) return;
        lastRefreshRequest = text;
        RefreshRequest parsed = parseRefreshRequest(text);
        if (parsed == null) {
            System.out.println("[Echo Agent] Rejected malformed refresh request (missing/invalid target Agent UUID or seq)");
            return;
        }
        if (parsed.seq <= lastRequestSeq) {
            // Duplicate or older sequence: never overwrite the receipt of a newer processed request.
            System.out.println("[Echo Agent] Ignored stale refresh request seq=" + parsed.seq + " (last=" + lastRequestSeq + ")");
            return;
        }
        lastRequestSeq = parsed.seq;
        if (!parsed.target.equals(session)) {
            System.out.println("[Echo Agent] Rejected refresh request for another Agent UUID: target=" + parsed.target + " current=" + session + " seq=" + parsed.seq);
            report("refresh_failed", "Rejected refresh request: target Agent UUID does not match this Agent", "spring", parsed.target, parsed.seq);
            return;
        }
        receiptTarget = parsed.target;
        receiptSeq = parsed.seq;
        long refreshStartNanos = System.nanoTime();
        try {
            SpringRefresher.Outcome outcome = SpringRefresher.refresh(instrumentation);
            long refreshMs = (System.nanoTime() - refreshStartNanos) / 1_000_000L;
            lastRefreshMs = refreshMs;
            lastSpringMs = outcome.springMs;
            lastXmlMs = outcome.xmlMs;
            report(outcome.state, outcome.message, "spring", session, parsed.seq);
        } catch (Throwable e) {
            long refreshMs = (System.nanoTime() - refreshStartNanos) / 1_000_000L;
            lastRefreshMs = refreshMs;
            lastSpringMs = 0L;
            lastXmlMs = 0L;
            report("refresh_failed", "Spring refresh failed: " + e, "spring", session, parsed.seq);
        }
    }

    /** refresh-only 启动时把残留请求文件标记为已读，既不刷新，也保留其序号防重放。 */
    private void ignoreStaleRefresh() {
        Path request = status.resolveSibling("refresh-request.json");
        try {
            if (!Files.isRegularFile(request, LinkOption.NOFOLLOW_LINKS)) return;
            String text = new String(Files.readAllBytes(request), StandardCharsets.UTF_8).trim();
            if (text.isEmpty()) return;
            lastRefreshRequest = text;
            RefreshRequest parsed = parseRefreshRequest(text);
            if (parsed != null) lastRequestSeq = parsed.seq;
            System.out.println("[Echo Agent] Ignored stale refresh request present at startup");
        } catch (IOException ignored) { /* 读取失败时下一轮 poll 仍会按新请求校验，不刷新残留内容。 */ }
    }

    private void initWatch() {
        try {
            watchService = FileSystems.getDefault().newWatchService();
            watchAvailable = true;
            for (Path root : roots) {
                if (Files.isDirectory(root, LinkOption.NOFOLLOW_LINKS)) registerTree(root, root);
            }
        } catch (Throwable e) {
            System.err.println("[Echo Agent] WatchService unavailable; using directory scan fallback: " + e);
            disableWatch();
        }
    }

    private void disableWatch() {
        watchAvailable = false;
        watchedKeys.clear();
        watchedDirs.clear();
        dirtyClasses.clear();
        dirtyRetries.clear();
        if (watchService != null) {
            try { watchService.close(); } catch (IOException ignored) { }
            watchService = null;
        }
    }

    private static final class WatchedDir {
        final Path root, dir;
        WatchedDir(Path root, Path dir) { this.root = root; this.dir = dir; }
    }

    private void registerDir(Path root, Path dir) {
        if (!watchAvailable || watchService == null || watchedDirs.containsKey(dir)) return;
        try {
            WatchKey key = dir.register(watchService,
                StandardWatchEventKinds.ENTRY_CREATE,
                StandardWatchEventKinds.ENTRY_MODIFY,
                StandardWatchEventKinds.ENTRY_DELETE);
            watchedKeys.put(key, new WatchedDir(root, dir));
            watchedDirs.put(dir, key);
        } catch (IOException | java.nio.file.ClosedWatchServiceException ignored) { }
    }

    private void registerTree(Path root, Path dir) {
        if (!watchAvailable) return;
        try {
            Files.walkFileTree(dir, new SimpleFileVisitor<Path>() {
                @Override public FileVisitResult preVisitDirectory(Path d, BasicFileAttributes attrs) {
                    if (!d.startsWith(root)) return FileVisitResult.SKIP_SUBTREE;
                    registerDir(root, d);
                    return FileVisitResult.CONTINUE;
                }
            });
        } catch (IOException ignored) { }
    }

    private void addTreeClasses(Path root, Path dir) {
        try (Stream<Path> paths = Files.walk(dir)) {
            Iterator<Path> it = paths.filter(p -> p.toString().endsWith(".class")
                && Files.isRegularFile(p, LinkOption.NOFOLLOW_LINKS)).iterator();
            while (it.hasNext()) {
                Path path = it.next();
                dirtyClasses.put(path, root);
                dirtyRetries.remove(path);
            }
        } catch (IOException ignored) { }
    }

    /** 非阻塞消费 WatchService 事件；只在脏 class 集合上做定向检查，不遍历全部 class。 */
    private boolean pollWatch() {
        if (!watchAvailable || watchService == null) return false;
        boolean worked = false;
        boolean overflow = false;
        try {
            WatchKey key;
            while ((key = watchService.poll()) != null) {
                WatchedDir wd = watchedKeys.get(key);
                if (wd == null) { key.cancel(); continue; }
                for (WatchEvent<?> event : key.pollEvents()) {
                    WatchEvent.Kind<?> kind = event.kind();
                    if (kind == StandardWatchEventKinds.OVERFLOW) { overflow = true; continue; }
                    Object context = event.context();
                    if (!(context instanceof Path)) continue;
                    Path child = wd.dir.resolve((Path) context).normalize();
                    boolean isClass = child.toString().endsWith(".class");
                    if (kind == StandardWatchEventKinds.ENTRY_CREATE) {
                        if (Files.isDirectory(child, LinkOption.NOFOLLOW_LINKS)) {
                            // 新目录（含内部类/迁包后目录）立即注册并收集其中的 class。
                            registerTree(wd.root, child);
                            addTreeClasses(wd.root, child);
                            worked = true;
                        } else if (isClass) {
                            dirtyClasses.put(child, wd.root);
                            dirtyRetries.remove(child);
                            worked = true;
                        }
                    } else if (kind == StandardWatchEventKinds.ENTRY_MODIFY) {
                        if (isClass && Files.isRegularFile(child, LinkOption.NOFOLLOW_LINKS)) {
                            dirtyClasses.put(child, wd.root);
                            dirtyRetries.remove(child);
                            worked = true;
                        }
                    } else if (kind == StandardWatchEventKinds.ENTRY_DELETE) {
                        // 保留 files 中的墓碑记录；删除文件只移除待重试脏项。
                        dirtyClasses.remove(child);
                        dirtyRetries.remove(child);
                    }
                }
                boolean valid = key.reset();
                if (!valid) {
                    watchedKeys.remove(key);
                    watchedDirs.remove(wd.dir);
                }
            }
            if (overflow) {
                // 事件队列溢出会丢事件：重建监听并执行一次完整兜底扫描。
                disableWatch();
                initWatch();
                scan();
                worked = true;
            }
            if (!dirtyClasses.isEmpty()) worked |= processDirtyClasses();
        } catch (java.nio.file.ClosedWatchServiceException e) {
            disableWatch();
        } catch (Throwable e) {
            // 监听失败不得中断主循环或停服：禁用监听后回退低频/常规目录扫描。
            System.err.println("[Echo Agent] Watch poll failed; keeping directory scan fallback: " + e);
            disableWatch();
            worked = true;
        }
        return worked;
    }

    private boolean processDirtyClasses() {
        if (dirtyClasses.isEmpty()) return false;
        List<ReloadOutcome> batch = new ArrayList<>();
        List<SpringRegistration> newComponents = new ArrayList<>();
        List<PendingReload> pendingReloads = new ArrayList<>();
        for (Path path : new ArrayList<Path>(dirtyClasses.keySet())) {
            Path root = dirtyClasses.get(path);
            if (root == null || !Files.isRegularFile(path, LinkOption.NOFOLLOW_LINKS)) {
                dirtyClasses.remove(path);
                dirtyRetries.remove(path);
                continue;
            }
            try {
                InspectResult result = inspect(root, path, newComponents);
                if (result.outcome != null) batch.add(result.outcome);
                if (result.pending != null) pendingReloads.add(result.pending);
                if (result.retry) {
                    dirtyRetries.put(path, 0);
                } else {
                    dirtyClasses.remove(path);
                    dirtyRetries.remove(path);
                }
            } catch (IOException e) {
                int retries = dirtyRetries.getOrDefault(path, 0) + 1;
                dirtyRetries.put(path, retries);
                if (retries >= 20) {
                    dirtyClasses.remove(path);
                    dirtyRetries.remove(path);
                }
            } catch (Exception e) {
                System.err.println("[Echo Agent] Inspect failed for " + path + ": " + e);
                dirtyClasses.remove(path);
                dirtyRetries.remove(path);
            }
        }
        flushSpringRegistrations(newComponents, batch);
        runPendingReloads(pendingReloads, batch);
        if (!batch.isEmpty()) reportBatch(batch);
        return true;
    }

    private final Map<Path, Long> mapperXmlStamps = new HashMap<>();

    private void scan() throws Exception {
        Set<Path> present = new HashSet<>();
        List<ReloadOutcome> batch = new ArrayList<>();
        List<SpringRegistration> newComponents = new ArrayList<>();
        List<PendingReload> pendingReloads = new ArrayList<>();
        boolean xmlDirty = false;
        for (Path root : roots) {
            if (!Files.isDirectory(root, LinkOption.NOFOLLOW_LINKS)) continue;
            try (Stream<Path> paths = Files.walk(root)) {
                Iterator<Path> it = paths.iterator();
                while (it.hasNext()) {
                    Path path = it.next();
                    if (Files.isDirectory(path, LinkOption.NOFOLLOW_LINKS)) {
                        if (watchAvailable) registerDir(root, path);
                        continue;
                    }
                    String pathStr = path.toString();
                    if (pathStr.endsWith(".xml") && pathStr.toLowerCase(Locale.ROOT).contains("mapper")
                            && Files.isRegularFile(path, LinkOption.NOFOLLOW_LINKS)) {
                        try {
                            long mtime = Files.getLastModifiedTime(path, LinkOption.NOFOLLOW_LINKS).toMillis();
                            Long prev = mapperXmlStamps.put(path, mtime);
                            if (initialized && prev != null && prev != mtime) xmlDirty = true;
                        } catch (IOException ignored) {}
                        continue;
                    }
                    if (!pathStr.endsWith(".class") || !Files.isRegularFile(path, LinkOption.NOFOLLOW_LINKS)) continue;
                    if (!present.add(path)) continue;
                    try {
                        InspectResult result = inspect(root, path, newComponents);
                        if (result.outcome != null) batch.add(result.outcome);
                        if (result.pending != null) pendingReloads.add(result.pending);
                        if (result.retry && initialized) {
                            dirtyClasses.put(path, root);
                            dirtyRetries.put(path, 0);
                        }
                    }
                    catch (IOException e) {
                        if (initialized) {
                            dirtyClasses.put(path, root);
                            dirtyRetries.put(path, 0);
                        }
                    }
                }
            }
        }
        flushSpringRegistrations(newComponents, batch);
        runPendingReloads(pendingReloads, batch);
        if (xmlDirty && initialized) {
            try {
                List<Object> contexts = SpringRefresher.FrameworkCacheRefresher.collectActiveContexts(instrumentation);
                int xmlReloaded = 0, xmlFailed = 0, xmlRestart = 0;
                List<String> xmlErrors = new ArrayList<>();
                for (Object ctx : contexts) {
                    MyBatisXmlReloader.Result xr = MyBatisXmlReloader.reloadChanged(ctx);
                    xmlReloaded += xr.reloaded;
                    xmlFailed += xr.failed;
                    xmlRestart += xr.restartRequired;
                    xmlErrors.addAll(xr.errors);
                }
                if (xmlRestart > 0) {
                    batch.add(new ReloadOutcome("restart_required", "MyBatisXML",
                        "MyBatis XML requires restart: " + String.join("; ", xmlErrors)));
                } else if (xmlFailed > 0) {
                    batch.add(new ReloadOutcome("partial_reload", "MyBatisXML",
                        "MyBatis XML reload failed: " + String.join("; ", xmlErrors)));
                } else if (xmlReloaded > 0) {
                    lastReload = System.currentTimeMillis();
                    reloaded++;
                    batch.add(new ReloadOutcome("reloaded", "MyBatisXML",
                        "MyBatis XML auto-reloaded: " + xmlReloaded + " file(s)"));
                }
            } catch (Throwable e) {
                batch.add(new ReloadOutcome("partial_reload", "MyBatisXML",
                    "MyBatis XML auto-reload failed: " + SpringRefresher.rootMessage(e)));
            }
        }
        if (!batch.isEmpty()) reportBatch(batch);
        // Keep tombstones: a deleted/recreated class may still be loaded in the JVM.
    }

    private static final class InspectResult {
        final ReloadOutcome outcome;
        final boolean retry;
        final PendingReload pending;
        InspectResult(ReloadOutcome outcome, boolean retry) { this(outcome, retry, null); }
        InspectResult(ReloadOutcome outcome, boolean retry, PendingReload pending) {
            this.outcome = outcome; this.retry = retry; this.pending = pending;
        }
    }

    private static final class PendingReload {
        final String name;
        final byte[] bytes;
        PendingReload(String name, byte[] bytes) { this.name = name; this.bytes = bytes; }
    }

    private void runPendingReloads(List<PendingReload> pendingReloads, List<ReloadOutcome> batch) {
        for (PendingReload pending : pendingReloads) {
            try {
                ReloadOutcome outcome = reload(pending.name, pending.bytes);
                if (outcome != null) batch.add(outcome);
            } catch (Throwable e) {
                batch.add(new ReloadOutcome("reload_failed", pending.name,
                    "Replacement rejected; last working class retained: " + e));
            }
        }
    }

    private InspectResult inspect(Path root, Path path, List<SpringRegistration> newComponents) throws Exception {
        BasicFileAttributes a = Files.readAttributes(path, BasicFileAttributes.class, LinkOption.NOFOLLOW_LINKS);
        Stamp previous = files.get(path);
        long modified = a.lastModifiedTime().toMillis();
        if (previous != null && previous.modified == modified && previous.size == a.size() && !previous.pending) {
            return new InspectResult(null, false);
        }
        if (a.size() > 16 * 1024 * 1024) return new InspectResult(null, false);
        byte[] bytes = Files.readAllBytes(path);
        BasicFileAttributes after = Files.readAttributes(path, BasicFileAttributes.class, LinkOption.NOFOLLOW_LINKS);
        if (after.size() != a.size() || !after.lastModifiedTime().equals(a.lastModifiedTime())) {
            return new InspectResult(null, true);
        }
        byte[] hash = MessageDigest.getInstance("SHA-256").digest(bytes);
        if (previous != null && Arrays.equals(previous.hash, hash) && !previous.pending) {
            files.put(path, new Stamp(modified, bytes.length, hash, false, false));
            return new InspectResult(null, false);
        }
        if (!initialized) {
            files.put(path, new Stamp(modified, bytes.length, hash, false, false));
            return new InspectResult(null, false);
        }
        // Require two successive identical reads to avoid partially written compiler output.
        if (previous == null || !previous.pending || !Arrays.equals(previous.hash, hash)) {
            // 只有基线中不存在、首次观测到的路径才算真正新文件；已有墓碑/旧产物保持 fresh=false。
            boolean fresh = previous == null || previous.fresh;
            files.put(path, new Stamp(modified, bytes.length, hash, true, fresh));
            return new InspectResult(null, true);
        }
        boolean fresh = previous.fresh;
        files.put(path, new Stamp(modified, bytes.length, hash, false, false));
        String name = root.relativize(path).toString().replace('\\', '.').replace('/', '.');
        name = name.substring(0, name.length() - 6);
        if (fresh && containsSpringComponentAnnotation(bytes)) {
            newComponents.add(new SpringRegistration(path, root, name, isSpringControllerComponent(bytes)));
            return new InspectResult(null, false);
        }
        return new InspectResult(null, false, new PendingReload(name, bytes));
    }

    private static boolean containsAscii(byte[] source, byte[] needle) {
        if (needle.length == 0 || source.length < needle.length) return false;
        outer:
        for (int i = 0; i <= source.length - needle.length; i++) {
            if (source[i] != needle[0]) continue;
            for (int j = 1; j < needle.length; j++) {
                if (source[i + j] != needle[j]) continue outer;
            }
            return true;
        }
        return false;
    }

    private static boolean containsAscii(byte[] source, String text) {
        return containsAscii(source, text.getBytes(StandardCharsets.UTF_8));
    }

    /** 只按 class 字节里的注解描述符判断，避免为了探测注解提前加载业务类。 */
    private static boolean containsSpringComponentAnnotation(byte[] bytes) {
        for (String annotation : SPRING_COMPONENT_ANNOTATIONS) {
            if (containsAscii(bytes, annotation)) return true;
        }
        return false;
    }

    private static boolean isSpringControllerComponent(byte[] bytes) {
        return containsAscii(bytes, "org/springframework/web/bind/annotation/RestController")
            || containsAscii(bytes, "org/springframework/stereotype/Controller");
    }

    private static final class SpringRegistration {
        final Path path, root;
        final String name;
        final boolean controller;
        int attempts;
        SpringRegistration(Path path, Path root, String name, boolean controller) {
            this.path = path;
            this.root = root;
            this.name = name;
            this.controller = controller;
        }
    }

    /** 同批先注册 Service/Component/Repository，再注册 Controller；缺依赖失败保留到下一批重试。 */
    private void flushSpringRegistrations(List<SpringRegistration> newComponents, List<ReloadOutcome> batch) {
        Map<Path, SpringRegistration> work = new LinkedHashMap<>();
        for (SpringRegistration pending : new ArrayList<>(pendingSpringRegistrations.values())) {
            if (!Files.isRegularFile(pending.path, LinkOption.NOFOLLOW_LINKS)) {
                pendingSpringRegistrations.remove(pending.path);
                failures.remove(pending.name);
                restartClasses.remove(pending.name);
                continue;
            }
            work.put(pending.path, pending);
        }
        for (SpringRegistration candidate : newComponents) {
            SpringRegistration pending = work.get(candidate.path);
            if (pending == null) work.put(candidate.path, candidate);
        }
        if (work.isEmpty()) return;
        List<Object> contexts = null;
        boolean contextsAttempted = false;
        for (int pass = 0; pass < 2; pass++) {
            for (SpringRegistration registration : new ArrayList<>(work.values())) {
                if (registration.controller != (pass == 1)) continue;
                String result;
                try {
                    if (!contextsAttempted) {
                        contexts = SpringRefresher.FrameworkCacheRefresher.collectActiveContexts(instrumentation);
                        contextsAttempted = true;
                    }
                    result = SpringChanges.register(registration.name, contexts, registration.root);
                } catch (Throwable e) {
                    result = "ERR:" + SpringRefresher.rootMessage(e);
                }
                result = result == null ? "" : result.trim();
                if (isFrameworkError(result)) {
                    registration.attempts++;
                    if (registration.attempts < MAX_SPRING_REGISTRATION_ATTEMPTS) {
                        pendingSpringRegistrations.put(registration.path, registration);
                    } else {
                        pendingSpringRegistrations.remove(registration.path);
                    }
                    batch.add(new ReloadOutcome("reload_failed", registration.name,
                        "New Spring component registration failed (bytecode was not reloaded): " + result));
                } else if (isFrameworkOk(result)) {
                    pendingSpringRegistrations.remove(registration.path);
                    lastReload = System.currentTimeMillis();
                    reloaded++;
                    batch.add(new ReloadOutcome("reloaded", registration.name,
                        "New Spring component registered: " + result));
                } else {
                    pendingSpringRegistrations.remove(registration.path);
                    batch.add(new ReloadOutcome("not_loaded", registration.name,
                        "New class is not loaded; Spring component registration did not apply"));
                }
            }
        }
    }

    private static boolean isFrameworkOk(String result) {
        return "OK".equals(result) || result.startsWith("OK:");
    }

    private static boolean isFrameworkError(String result) {
        return "ERR".equals(result) || result.startsWith("ERR:");
    }

    private interface FrameworkHandler {
        String apply(Class<?> type, List<Object> contexts);
    }

    private static void runFrameworkHandler(String label, FrameworkHandler handler, Class<?> target,
                                            List<Object> contexts, List<String> notes, List<String> errors) {
        try {
            String result = handler.apply(target, contexts);
            if (result == null) return;
            String text = result.trim();
            if (text.isEmpty()) return;
            if (isFrameworkOk(text)) notes.add(label + " " + text);
            else if (isFrameworkError(text)) errors.add(label + " " + text);
            else errors.add(label + " returned " + text);
        } catch (Throwable e) {
            String reason = SpringRefresher.rootMessage(e);
            errors.add(label + " threw " + reason);
            System.err.println("[Echo Agent] " + label + " failed for " + target.getName() + ": " + reason);
        }
    }

    private static final class ReloadOutcome {
        final String state, className, message;
        ReloadOutcome(String state, String className, String message) {
            this.state = state; this.className = className; this.message = message;
        }
    }

    /** 把 JVM UnsupportedOperationException 原因翻译成简短直观的结构变化标签。 */
    private static String formatStructuralReason(String raw) {
        if (raw == null || raw.isEmpty()) return "类结构变化";
        String lower = raw.toLowerCase(java.util.Locale.ROOT);
        if (lower.contains("method") && (lower.contains("add") || lower.contains("delete"))) return "加/删方法";
        if (lower.contains("method") && lower.contains("signature")) return "改方法签名";
        if (lower.contains("schema")) return "加/删字段";
        if (lower.contains("hierarchy") || lower.contains("superclass") || lower.contains("interface")) return "类层级变化";
        if (lower.contains("modifiers") || lower.contains("annotation")) return "改修饰符/注解";
        return "类结构变化";
    }

    private ReloadOutcome reload(String name, byte[] bytes) {
        if (name.equals("module-info") || name.startsWith("dev.echo.agent.")) return null;
        long candidates = roots.stream().filter(root -> Files.isRegularFile(root.resolve(name.replace('.', '/') + ".class"))).count();
        if (candidates > 1) return new ReloadOutcome("restart_required", name, "Restart required: duplicate class name across configured output roots");
        Class<?> target = null;
        for (Class<?> type : instrumentation.getAllLoadedClasses()) {
            if (!type.getName().equals(name)) continue;
            if (target != null) return new ReloadOutcome("restart_required", name, "Restart required: duplicate class name across class loaders; refusing ambiguous replacement");
            target = type;
        }
        if (target == null) return new ReloadOutcome("not_loaded", name, "Class is not loaded; normal classpath must contain new classes");
        if (!instrumentation.isModifiableClass(target)) return new ReloadOutcome("restart_required", name, "Restart required: JVM reports this class as unmodifiable");
        try {
            instrumentation.redefineClasses(new ClassDefinition(target, bytes));
            lastReload = System.currentTimeMillis();
            reloaded++;
            List<String> notes = new ArrayList<>();
            List<String> errors = new ArrayList<>();
            List<Object> contexts = new ArrayList<>();
            try {
                contexts = SpringRefresher.FrameworkCacheRefresher.collectActiveContexts(instrumentation);
            } catch (Throwable e) {
                errors.add("collectActiveContexts threw " + SpringRefresher.rootMessage(e));
            }
            runFrameworkHandler("SpringChanges", SpringChanges::inject, target, contexts, notes, errors);
            runFrameworkHandler("SpringBeans", SpringChanges::refreshConfigurationBeans, target, contexts, notes, errors);
            String extra = SpringRefresher.FrameworkCacheRefresher.afterRedefine(target, contexts, errors);
            if (!extra.isEmpty()) notes.add(extra);
            runFrameworkHandler("TransactionChanges", TransactionChanges::refresh, target, contexts, notes, errors);
            runFrameworkHandler("MyBatisChanges", MyBatisChanges::refresh, target, contexts, notes, errors);
            if (!errors.isEmpty()) {
                String message = "Method bodies replaced, but framework refresh failed: " + String.join("; ", errors);
                if (!notes.isEmpty()) message += " (" + String.join("; ", notes) + ")";
                return new ReloadOutcome("partial_reload", name, message);
            }
            return new ReloadOutcome("reloaded", name, notes.isEmpty() ? "Method bodies replaced successfully" : "Method bodies replaced successfully (" + String.join("; ", notes) + ")");
        } catch (UnsupportedOperationException e) {
            return new ReloadOutcome("restart_required", name, "Restart required (" + formatStructuralReason(e.getMessage()) + "): " + e.getMessage());
        } catch (Exception | LinkageError e) {
            return new ReloadOutcome("reload_failed", name, "Replacement rejected; last working class retained: " + e);
        }
    }

    /**
     * 把一次扫描内的全部类结果合并成一条状态，避免同批“部分成功”被最后一条成功或失败覆盖：
     * 仍有未解决失败/需重启时绝不写 reloaded，而是 partial_reload；全部成功后恢复 reloaded。
     */
    private synchronized void reportBatch(List<ReloadOutcome> outcomes) {
        if (stopped) return;
        int batchReloaded = 0, batchRestart = 0, batchFailed = 0, batchOther = 0;
        List<String> classes = new ArrayList<>();
        for (ReloadOutcome outcome : outcomes) {
            if (!classes.contains(outcome.className)) classes.add(outcome.className);
            if (outcome.state.equals("reloaded")) {
                batchReloaded++;
                failures.remove(outcome.className);
                restartClasses.remove(outcome.className);
            } else if (outcome.state.equals("partial_reload")) {
                batchReloaded++;
                failures.put(outcome.className, outcome.message);
                restartClasses.remove(outcome.className);
            } else if (outcome.state.equals("restart_required")) {
                batchRestart++;
                failures.put(outcome.className, outcome.message);
                restartClasses.add(outcome.className);
            } else if (outcome.state.equals("reload_failed")) {
                batchFailed++;
                failures.put(outcome.className, outcome.message);
                restartClasses.remove(outcome.className);
            } else {
                batchOther++;
            }
        }
        boolean pending = !failures.isEmpty() || !restartClasses.isEmpty();
        String state;
        if (batchReloaded > 0) {
            state = pending || batchOther > 0 ? "partial_reload" : "reloaded";
        } else if (batchRestart > 0 || !restartClasses.isEmpty()) {
            state = "restart_required";
        } else if (batchFailed > 0 || !failures.isEmpty()) {
            state = "reload_failed";
        } else {
            state = "not_loaded";
        }
        String message;
        if (outcomes.size() == 1 && outcomes.get(0).state.equals("partial_reload")) {
            message = outcomes.get(0).message;
        } else if (outcomes.size() == 1 && batchReloaded == 1 && !pending && batchOther == 0) {
            message = outcomes.get(0).message;
        } else if (outcomes.size() == 1 && batchReloaded == 0) {
            message = outcomes.get(0).message;
        } else {
            StringBuilder summary = new StringBuilder("Batch reload: ")
                .append(batchReloaded).append(" reloaded, ")
                .append(batchRestart + batchFailed).append(" failed")
                .append(", ").append(batchOther).append(" not loaded");
            if (!failures.isEmpty()) {
                summary.append("; pending failures: ").append(failures.size()).append(" [")
                    .append(String.join(", ", failures.keySet())).append("]");
            }
            if (!restartClasses.isEmpty()) {
                summary.append("; restart required for: ")
                    .append(String.join(", ", new TreeSet<>(restartClasses)));
            }
            message = summary.toString();
        }
        String className = String.join(",", classes);
        StringJoiner errors = new StringJoiner(",", "{", "}");
        failures.forEach((name, reason) -> errors.add(quote(name) + ":" + quote(reason)));
        long now = System.currentTimeMillis();
        String pid = java.lang.management.ManagementFactory.getRuntimeMXBean().getName().split("@")[0];
        String json = "{\"engine\":\"echo\",\"mode\":" + quote(refreshOnly ? "refresh-only" : "reload") + ",\"session\":" + quote(session) + ",\"pid\":" + quote(pid)
            + ",\"state\":" + quote(state) + ",\"updated_at\":" + now + ",\"last_reload_at\":" + lastReload
            + ",\"reload_count\":" + reloaded + ",\"pending_failures\":" + failures.size() + ",\"pending_restart\":" + !restartClasses.isEmpty()
            + ",\"failures\":" + errors + ",\"class\":" + quote(className) + ",\"message\":" + quote(message)
            + ",\"request_target\":" + quote(receiptTarget) + ",\"request_seq\":" + receiptSeq
            + ",\"refresh_ms\":" + lastRefreshMs + ",\"spring_ms\":" + lastSpringMs + ",\"xml_ms\":" + lastXmlMs
            + ",\"host_session\":\"\"}\n";
        boolean sameAsOnlyOutcome = outcomes.size() == 1
            && outcomes.get(0).state.equals(state) && outcomes.get(0).className.equals(className) && outcomes.get(0).message.equals(message);
        if (!sameAsOnlyOutcome) {
            for (ReloadOutcome outcome : outcomes) {
                System.out.println("[Echo Agent] " + Instant.ofEpochMilli(now) + " " + outcome.state + " " + outcome.className + " " + outcome.message);
            }
        }
        System.out.println("[Echo Agent] " + Instant.ofEpochMilli(now) + " " + state + " " + className + " " + message);
        writeStatus(json);
    }

    private void report(String state, String message, String className) {
        report(state, message, className, "", 0L);
    }

    private synchronized void report(String state, String message, String className, String requestTarget, long requestSeq) {
        if (stopped && !state.equals("stopped")) return;
        if (state.equals("restart_required") || state.equals("reload_failed")) {
            failures.put(className, message);
            if (state.equals("restart_required")) restartClasses.add(className);
        } else if (state.equals("reloaded")) {
            failures.remove(className);
            restartClasses.remove(className);
        }
        StringJoiner errors = new StringJoiner(",", "{", "}");
        failures.forEach((name, reason) -> errors.add(quote(name) + ":" + quote(reason)));
        long now = System.currentTimeMillis();
        String pid = java.lang.management.ManagementFactory.getRuntimeMXBean().getName().split("@")[0];
        String shownTarget = requestTarget.isEmpty() ? receiptTarget : requestTarget;
        long shownSeq = requestTarget.isEmpty() ? receiptSeq : requestSeq;
        String json = "{\"engine\":\"echo\",\"mode\":" + quote(refreshOnly ? "refresh-only" : "reload") + ",\"session\":" + quote(session) + ",\"pid\":" + quote(pid)
            + ",\"state\":" + quote(state) + ",\"updated_at\":" + now + ",\"last_reload_at\":" + lastReload
            + ",\"reload_count\":" + reloaded + ",\"pending_failures\":" + failures.size() + ",\"pending_restart\":" + !restartClasses.isEmpty()
            + ",\"failures\":" + errors + ",\"class\":" + quote(className) + ",\"message\":" + quote(message)
            + ",\"request_target\":" + quote(shownTarget) + ",\"request_seq\":" + shownSeq
            + ",\"refresh_ms\":" + lastRefreshMs + ",\"spring_ms\":" + lastSpringMs + ",\"xml_ms\":" + lastXmlMs
            + ",\"host_session\":\"\"}\n";
        System.out.println("[Echo Agent] " + Instant.ofEpochMilli(now) + " " + state + " " + className + " " + message);
        writeStatus(json);
    }

    private void writeStatus(String json) {
        byte[] bytes = json.getBytes(StandardCharsets.UTF_8);
        IOException last = null;
        // Windows 上外部读取者短暂打开 status.json 会让原子替换报 AccessDeniedException；
        // 单次失败就丢弃会永久留下过期状态，因此重试写入与替换，最后才明确报错。
        for (int attempt = 0; attempt < 20; attempt++) {
            Path temp = status.resolveSibling("status.json.tmp");
            try {
                Files.write(temp, bytes);
                try { Files.move(temp, status, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE); }
                catch (AtomicMoveNotSupportedException e) { Files.move(temp, status, StandardCopyOption.REPLACE_EXISTING); }
                return;
            } catch (IOException e) {
                last = e;
                try { Thread.sleep(25); }
                catch (InterruptedException interrupted) { Thread.currentThread().interrupt(); break; }
            }
        }
        System.err.println("[Echo Agent] Cannot write status after retries: " + last);
    }

    private static String quote(String s) {
        StringBuilder out = new StringBuilder("\"");
        for (char c : s.toCharArray()) {
            if (c == '"' || c == '\\') out.append('\\').append(c);
            else if (c < 32) out.append(String.format("\\u%04x", (int) c));
            else out.append(c);
        }
        return out.append('"').toString();
    }

    private static final class RefreshRequest {
        final String target;
        final long seq;
        RefreshRequest(String target, long seq) { this.target = target; this.seq = seq; }
    }

    /**
     * 只解析顶层 JSON 对象的 target 与 seq；严格拒绝缺失、重复、非正数或末尾多余内容，
     * 其他字段（classes/config/session）合法跳过；不把请求中的 session 持久化为绑定。
     */
    private static RefreshRequest parseRefreshRequest(String text) {
        if (text == null) return null;
        JsonReader r = new JsonReader(text);
        r.ws();
        if (!r.take('{')) return null;
        String target = null;
        Long seq = null;
        r.ws();
        if (r.take('}')) return null;
        while (true) {
            r.ws();
            String key = r.string();
            if (key == null) return null;
            r.ws();
            if (!r.take(':')) return null;
            r.ws();
            if ("target".equals(key)) {
                if (target != null) return null;
                target = r.string();
                if (target == null) return null;
            } else if ("seq".equals(key)) {
                if (seq != null) return null;
                seq = r.positiveLong();
                if (seq == null) return null;
            } else if (!r.skipValue()) {
                return null;
            }
            r.ws();
            if (r.take(',')) continue;
            if (r.take('}')) break;
            return null;
        }
        r.ws();
        if (!r.atEnd() || target == null || seq == null || target.trim().isEmpty() || seq <= 0) return null;
        return new RefreshRequest(target, seq);
    }

    private static final class JsonReader {
        final String s;
        int i;
        JsonReader(String s) { this.s = s; }
        boolean atEnd() { return i >= s.length(); }
        void ws() {
            while (i < s.length()) {
                char c = s.charAt(i);
                if (c == ' ' || c == '\n' || c == '\r' || c == '\t') i++;
                else break;
            }
        }
        boolean take(char expected) {
            if (i < s.length() && s.charAt(i) == expected) { i++; return true; }
            return false;
        }
        String string() {
            if (!take('"')) return null;
            StringBuilder out = new StringBuilder();
            while (i < s.length()) {
                char c = s.charAt(i++);
                if (c == '"') return out.toString();
                if (c < 32) return null;
                if (c != '\\') { out.append(c); continue; }
                if (i >= s.length()) return null;
                char esc = s.charAt(i++);
                switch (esc) {
                    case '"': case '\\': case '/': out.append(esc); break;
                    case 'b': out.append('\b'); break;
                    case 'f': out.append('\f'); break;
                    case 'n': out.append('\n'); break;
                    case 'r': out.append('\r'); break;
                    case 't': out.append('\t'); break;
                    case 'u':
                        if (i + 4 > s.length()) return null;
                        try { out.append((char) Integer.parseInt(s.substring(i, i + 4), 16)); }
                        catch (NumberFormatException e) { return null; }
                        i += 4;
                        break;
                    default: return null;
                }
            }
            return null;
        }
        Long positiveLong() {
            int start = i;
            if (i >= s.length() || s.charAt(i) < '1' || s.charAt(i) > '9') return null;
            i++;
            while (i < s.length() && s.charAt(i) >= '0' && s.charAt(i) <= '9') i++;
            if (i < s.length() && (s.charAt(i) == '.' || s.charAt(i) == 'e' || s.charAt(i) == 'E')) return null;
            try {
                long value = Long.parseLong(s.substring(start, i));
                return value > 0 ? value : null;
            } catch (NumberFormatException e) { return null; }
        }
        boolean skipValue() {
            ws();
            if (atEnd()) return false;
            char c = s.charAt(i);
            if (c == '"') return string() != null;
            if (c == '{') {
                i++;
                ws();
                if (take('}')) return true;
                while (true) {
                    ws();
                    if (string() == null) return false;
                    ws();
                    if (!take(':')) return false;
                    if (!skipValue()) return false;
                    ws();
                    if (take(',')) continue;
                    return take('}');
                }
            }
            if (c == '[') {
                i++;
                ws();
                if (take(']')) return true;
                while (true) {
                    if (!skipValue()) return false;
                    ws();
                    if (take(',')) continue;
                    return take(']');
                }
            }
            for (String literal : new String[]{"null", "true", "false"}) {
                if (s.startsWith(literal, i)) { i += literal.length(); return true; }
            }
            int start = i;
            if (s.charAt(i) == '-') i++;
            while (i < s.length() && Character.isDigit(s.charAt(i))) i++;
            if (i < s.length() && (s.charAt(i) == '.' || s.charAt(i) == 'e' || s.charAt(i) == 'E')) {
                i++;
                if (i < s.length() && (s.charAt(i) == '+' || s.charAt(i) == '-')) i++;
                while (i < s.length() && Character.isDigit(s.charAt(i))) i++;
            }
            return i > start;
        }
    }

    private static final class Stamp {
        final long modified, size;
        final byte[] hash;
        final boolean pending;
        final boolean fresh;
        Stamp(long modified, long size, byte[] hash, boolean pending, boolean fresh) {
            this.modified = modified; this.size = size; this.hash = hash; this.pending = pending; this.fresh = fresh;
        }
    }
}

/**
 * 在目标 JVM 内刷新 Spring，不重定义任何类、不重启上下文。
 * 通过 Spring 自带的 LiveBeansView.getApplicationContexts() 拿到所有活动上下文，
 * 优先调用 Spring Cloud 的 ContextRefresher.refresh()；没有它时退回 RefreshScope.refreshAll()
 * 或 ConfigurationPropertiesRebinder.rebind()。全部用反射，Agent 不依赖 Spring jar。
 */
final class SpringRefresher {
    static final class Outcome {
        final String state, message;
        final long springMs, xmlMs;
        Outcome(String state, String message) { this(state, message, 0L, 0L); }
        Outcome(String state, String message, long springMs, long xmlMs) {
            this.state = state; this.message = message; this.springMs = springMs; this.xmlMs = xmlMs;
        }
    }

    /** 按优先级排列：ContextRefresher.refresh() 已包含 RefreshScope 与 rebinder，命中后不再重复调用。 */
    private static final String[][] REFRESH_BEANS = {
        {"org.springframework.cloud.context.refresh.ContextRefresher", "refresh"},
        {"org.springframework.cloud.context.scope.refresh.RefreshScope", "refreshAll"},
        {"org.springframework.cloud.context.properties.ConfigurationPropertiesRebinder", "rebind"},
    };

    static Outcome refresh(Instrumentation instrumentation) {
        List<Object> contexts = new ArrayList<>();
        List<String> diag = new ArrayList<>();
        boolean sawLiveBeansView = false;
        for (Class<?> type : instrumentation.getAllLoadedClasses()) {
            if (!"org.springframework.context.support.LiveBeansView".equals(type.getName())) continue;
            sawLiveBeansView = true;
            try {
                // Spring 5/6 的 applicationContexts 是 private static final 字段（registerApplicationContext 包内可见）；
                // 没有公开的 getApplicationContexts()，必须反射读字段。Spring 类位于未命名模块，setAccessible 合法。
                java.lang.reflect.Field field = type.getDeclaredField("applicationContexts");
                field.setAccessible(true);
                Object found = field.get(null);
                if (found instanceof Iterable) {
                    for (Object ctx : (Iterable<?>) found) {
                        if (ctx != null && !containsIdentity(contexts, ctx)) contexts.add(ctx);
                    }
                }
            } catch (Throwable e) {
                addDiag(diag, "LiveBeansView." + e.getClass().getName());
            }
        }
        if (!sawLiveBeansView) {
            addDiag(diag, "LiveBeansView not loaded");
        } else if (contexts.isEmpty()) {
            addDiag(diag, "LiveBeansView applicationContexts empty");
        }
        if (contexts.isEmpty()) {
            collectAdminMBeanContexts(contexts, diag);
        }
        if (contexts.isEmpty()) {
            String message = "No active Spring application context found; nothing to refresh";
            if (!diag.isEmpty()) message += " (" + String.join("; ", diag) + ")";
            return new Outcome("refresh_skipped", message);
        }
        long springStartNanos = System.nanoTime();
        int refreshed = 0, failed = 0, idle = 0;
        List<String> errors = new ArrayList<>();
        for (Object ctx : contexts) {
            ClassLoader loader = ctx.getClass().getClassLoader();
            boolean handled = false;
            for (String[] spec : REFRESH_BEANS) {
                Class<?> beanType;
                try { beanType = Class.forName(spec[0], false, loader); }
                catch (Throwable missing) { continue; }
                Map<?, ?> beans;
                try {
                    Object raw = ctx.getClass().getMethod("getBeansOfType", Class.class).invoke(ctx, beanType);
                    if (!(raw instanceof Map)) continue;
                    beans = (Map<?, ?>) raw;
                } catch (Throwable e) {
                    failed++; errors.add(spec[0] + ": " + rootMessage(e)); handled = true; break;
                }
                if (beans.isEmpty()) continue;
                handled = true;
                for (Object bean : beans.values()) {
                    try {
                        beanType.getMethod(spec[1]).invoke(bean);
                        refreshed++;
                    } catch (Throwable e) {
                        failed++; errors.add(spec[0] + "." + spec[1] + ": " + rootMessage(e));
                    }
                }
                break;
            }
            if (!handled) idle++;
        }
        long springMs = (System.nanoTime() - springStartNanos) / 1_000_000L;
        long xmlStartNanos = System.nanoTime();
        int xmlReloaded = 0;
        int xmlFailed = 0;
        int xmlRestart = 0;
        int xmlSkipped = 0;
        for (Object ctx : contexts) {
            try {
                MyBatisXmlReloader.Result xml = MyBatisXmlReloader.reloadChanged(ctx);
                xmlReloaded += xml.reloaded;
                xmlFailed += xml.failed;
                xmlRestart += xml.restartRequired;
                xmlSkipped += xml.skipped;
                errors.addAll(xml.errors);
            } catch (Throwable e) {
                xmlFailed++;
                errors.add("MyBatisXML: " + rootMessage(e));
            }
        }
        long xmlMs = (System.nanoTime() - xmlStartNanos) / 1_000_000L;
        int jacksonFlushed = FrameworkCacheRefresher.flushJacksonCaches(contexts);
        String summary = "Spring refresh: " + refreshed + " refreshed, " + failed + " failed, " + idle + " context(s) without refresh beans";
        if (jacksonFlushed > 0) summary += "; Jackson: " + jacksonFlushed + " mapper(s) flushed";
        if (xmlReloaded > 0 || xmlFailed > 0 || xmlRestart > 0 || xmlSkipped > 0) {
            summary += "; MyBatis XML: " + xmlReloaded + " reloaded, " + xmlFailed + " failed";
            if (xmlRestart > 0) summary += ", " + xmlRestart + " restart required (manual restart required; not auto-stop)";
            if (xmlSkipped > 0) {
                summary += ", " + xmlSkipped + " skipped (non-local jar/classpath; existence != modification; not counted as reloaded)";
            }
        }
        if (xmlRestart > 0) {
            StringBuilder out = new StringBuilder(summary);
            if (!errors.isEmpty()) out.append(" (").append(String.join("; ", errors)).append(")");
            return new Outcome("restart_required", out.toString(), springMs, xmlMs);
        }
        if (!errors.isEmpty()) {
            StringBuilder out = new StringBuilder(summary).append(" (");
            for (int i = 0; i < errors.size(); i++) { if (i > 0) out.append("; "); out.append(errors.get(i)); }
            return new Outcome("refresh_failed", out.append(")").toString(), springMs, xmlMs);
        }
        if (refreshed > 0 || xmlReloaded > 0) return new Outcome("refreshed", summary, springMs, xmlMs);
        return new Outcome("refresh_skipped", summary, springMs, xmlMs);
    }

    /**
     * 轻量框架缓存刷新（纯反射，不依赖任何框架 JAR）：
     * - Jackson ObjectMapper 序列化/反序列化缓存清理；
     * - 识别被重定义的 Controller / MyBatis-Plus 实体类并给出简短提示。
     */
    static final class FrameworkCacheRefresher {
        static String afterRedefine(Class<?> target, List<Object> contexts, List<String> errors) {
            if (target == null) return "";
            List<String> notes = new ArrayList<>();
            boolean isController = false;
            boolean isControllerAdvice = false;
            boolean isEntity = false;
            try {
                for (java.lang.annotation.Annotation ann : target.getDeclaredAnnotations()) {
                    String annName = ann.annotationType().getName();
                    if ("org.springframework.web.bind.annotation.RestController".equals(annName)
                            || "org.springframework.stereotype.Controller".equals(annName)) {
                        isController = true;
                    } else if ("org.springframework.web.bind.annotation.RestControllerAdvice".equals(annName)
                            || "org.springframework.web.bind.annotation.ControllerAdvice".equals(annName)) {
                        isControllerAdvice = true;
                    } else if ("com.baomidou.mybatisplus.annotation.TableName".equals(annName)) {
                        isEntity = true;
                    }
                }
            } catch (Throwable ignored) {}
            if (isController) notes.add("Controller updated");
            if (isControllerAdvice) notes.add("ControllerAdvice updated");
            if (isEntity) notes.add("MP entity updated");
            try {
                int flushed = flushJacksonCaches(contexts);
                if (flushed > 0) notes.add("Jackson cache flushed");
                if (isController) {
                    int routeStatus = refreshControllerMappings(contexts, target);
                    if (routeStatus > 0) notes.add("routes refreshed");
                    else if (routeStatus < 0) errors.add("Controller route refresh failed for " + target.getName() + (lastRouteError.isEmpty() ? "" : ": " + lastRouteError));
                }
                if (isControllerAdvice) {
                    int adviceStatus = refreshControllerAdvice(contexts, target);
                    if (adviceStatus > 0) notes.add("ControllerAdvice refreshed");
                    else if (adviceStatus < 0) errors.add("ControllerAdvice refresh failed for " + target.getName());
                }
            } catch (Throwable e) {
                System.err.println("[Echo Agent] Framework cache refresh failed: " + e);
                errors.add("Framework cache refresh failed for " + target.getName() + ": " + rootMessage(e));
            }
            return String.join("; ", notes);
        }

        /**
         * 刷新被重定义的 @ControllerAdvice / @RestControllerAdvice 在
         * ExceptionHandlerExceptionResolver 中的异常处理器缓存。
         */
        @SuppressWarnings("unchecked")
        static int refreshControllerAdvice(List<Object> contexts, Class<?> target) {
            if (contexts == null || contexts.isEmpty() || target == null) return 0;
            int refreshed = 0;
            boolean anyFailed = false;
            for (Object ctx : contexts) {
                try {
                    ClassLoader loader = ctx.getClass().getClassLoader();
                    Class<?> resolverType = Class.forName(
                            "org.springframework.web.servlet.mvc.method.annotation.ExceptionHandlerExceptionResolver",
                            false, loader);
                    Class<?> methodResolverType = Class.forName(
                            "org.springframework.web.method.annotation.ExceptionHandlerMethodResolver",
                            false, loader);
                    Object rawResolvers = ctx.getClass().getMethod("getBeansOfType", Class.class).invoke(ctx, resolverType);
                    if (!(rawResolvers instanceof Map)) continue;
                    clearSpringCaches(loader);
                    for (Object resolver : ((Map<?, ?>) rawResolvers).values()) {
                        if (resolver == null) continue;
                        java.lang.reflect.Field cacheField = findFieldRecursive(resolver.getClass(), "exceptionHandlerAdviceCache");
                        if (cacheField == null) continue;
                        cacheField.setAccessible(true);
                        Object rawCache = cacheField.get(resolver);
                        if (!(rawCache instanceof Map)) continue;
                        Map<Object, Object> cache = (Map<Object, Object>) rawCache;
                        boolean matched = false;
                        for (Map.Entry<Object, Object> entry : new ArrayList<>(cache.entrySet())) {
                            Object adviceBean = entry.getKey();
                            if (adviceBean == null) continue;
                            Class<?> beanType = null;
                            try {
                                Object bt = adviceBean.getClass().getMethod("getBeanType").invoke(adviceBean);
                                if (bt instanceof Class<?>) beanType = (Class<?>) bt;
                            } catch (Throwable ignored) {}
                            if (beanType != null && target.isAssignableFrom(beanType)) {
                                Object fresh = methodResolverType.getConstructor(Class.class).newInstance(target);
                                cache.put(adviceBean, fresh);
                                matched = true;
                                refreshed++;
                            }
                        }
                        if (!matched) {
                            java.lang.reflect.Method init = findMethod(resolver.getClass(), "initExceptionHandlerAdviceCache");
                            if (init != null) {
                                init.setAccessible(true);
                                init.invoke(resolver);
                                refreshed++;
                            }
                        }
                    }
                } catch (Throwable e) {
                    anyFailed = true;
                    System.err.println("[Echo Agent] ControllerAdvice refresh failed for " + target.getName() + ": " + rootMessage(e));
                }
            }
            if (anyFailed) return -1;
            return refreshed;
        }

        private static java.lang.reflect.Field findFieldRecursive(Class<?> type, String name) {
            Class<?> cur = type;
            while (cur != null) {
                try {
                    return cur.getDeclaredField(name);
                } catch (NoSuchFieldException ignored) {
                    cur = cur.getSuperclass();
                }
            }
            return null;
        }

        static List<Object> collectActiveContexts(Instrumentation instrumentation) {
            List<Object> contexts = new ArrayList<>();
            for (Class<?> type : instrumentation.getAllLoadedClasses()) {
                if (!"org.springframework.context.support.LiveBeansView".equals(type.getName())) continue;
                try {
                    java.lang.reflect.Field field = type.getDeclaredField("applicationContexts");
                    field.setAccessible(true);
                    Object found = field.get(null);
                    if (found instanceof Iterable) {
                        for (Object ctx : (Iterable<?>) found) {
                            if (ctx != null && !containsIdentity(contexts, ctx)) contexts.add(ctx);
                        }
                    }
                } catch (Throwable ignored) {}
            }
            return contexts;
        }

        static int flushJacksonCaches(List<Object> contexts) {
            if (contexts == null || contexts.isEmpty()) return 0;
            int flushed = 0;
            for (Object ctx : contexts) {
                try {
                    ClassLoader loader = ctx.getClass().getClassLoader();
                    Class<?> omType = Class.forName("com.fasterxml.jackson.databind.ObjectMapper", false, loader);
                    Object raw = ctx.getClass().getMethod("getBeansOfType", Class.class).invoke(ctx, omType);
                    if (!(raw instanceof Map)) continue;
                    for (Object mapper : ((Map<?, ?>) raw).values()) {
                        if (mapper == null) continue;
                        if (flushSingleObjectMapper(mapper)) flushed++;
                    }
                } catch (Throwable ignored) {}
            }
            return flushed;
        }

        /**
         * 仅针对刚被重定义的 Controller 类（含 CGLIB 代理子类）轻量刷新 RequestMappingHandlerMapping：
         * 注销前保留原映射快照，若重扫描失败则尝试回滚原映射并输出错误，绝不静默丢路由。
         * 返回 >0 表示刷新成功数，0 表示无匹配映射，<0 表示刷新失败。
         */
        static volatile String lastRouteError = "";

        static int refreshControllerMappings(List<Object> contexts, Class<?> target) {
            lastRouteError = "";
            if (contexts == null || contexts.isEmpty() || target == null) return 0;
            int refreshed = 0;
            boolean anyFailed = false;
            for (Object ctx : contexts) {
                try {
                    ClassLoader loader = ctx.getClass().getClassLoader();
                    Class<?> hmType = Class.forName(
                            "org.springframework.web.servlet.mvc.method.annotation.RequestMappingHandlerMapping",
                            false, loader);
                    Class<?> infoType = Class.forName(
                            "org.springframework.web.servlet.mvc.method.RequestMappingInfo",
                            false, loader);
                    Object rawBeanNames = ctx.getClass().getMethod("getBeanNamesForType", Class.class).invoke(ctx, target);
                    if (!(rawBeanNames instanceof String[])) continue;
                    String[] beanNames = (String[]) rawBeanNames;
                    if (beanNames.length == 0) continue;
                    java.util.Set<String> beanNameSet = new java.util.HashSet<>(java.util.Arrays.asList(beanNames));
                    Object rawMappings = ctx.getClass().getMethod("getBeansOfType", Class.class).invoke(ctx, hmType);
                    if (!(rawMappings instanceof Map)) continue;
                    for (Object mapping : ((Map<?, ?>) rawMappings).values()) {
                        if (mapping == null) continue;
                        // 跳过 Spring Boot Actuator 的 ControllerEndpointHandlerMapping，避免对普通 Controller 调用 detectHandlerMethods 时触发 endpoint==null 的 NPE。
                        if (mapping.getClass().getName().contains("actuate.endpoint")) continue;
                        java.lang.reflect.Method detect = findMethod(mapping.getClass(), "detectHandlerMethods", Object.class);
                        java.lang.reflect.Method getHandlerMethods = findMethod(mapping.getClass(), "getHandlerMethods");
                        // Spring 5.3 AbstractHandlerMethodMapping<T> 的泛型擦除签名是 Object，优先精确签名再回退。
                        java.lang.reflect.Method unregister = findMappingMethod(mapping.getClass(), "unregisterMapping", infoType);
                        java.lang.reflect.Method register = findMappingMethod(mapping.getClass(), "registerMapping", infoType, Object.class, java.lang.reflect.Method.class);
                        List<String> missing = new ArrayList<>();
                        if (detect == null) missing.add("detectHandlerMethods(Object)");
                        if (getHandlerMethods == null) missing.add("getHandlerMethods()");
                        if (unregister == null) missing.add("unregisterMapping(" + infoType.getName() + "|Object)");
                        if (register == null) missing.add("registerMapping(" + infoType.getName() + "|Object,Object,Method)");
                        if (!missing.isEmpty()) {
                            anyFailed = true;
                            System.err.println("[Echo Agent] Route refresh failed for " + target.getName()
                                    + ": handler mapping method missing: " + String.join(", ", missing));
                            continue;
                        }
                        detect.setAccessible(true);
                        unregister.setAccessible(true);
                        register.setAccessible(true);
                        Object methodsRaw = getHandlerMethods.invoke(mapping);
                        List<Object[]> snapshots = new ArrayList<>();
                        if (methodsRaw instanceof Map) {
                            for (Map.Entry<?, ?> entry : ((Map<?, ?>) methodsRaw).entrySet()) {
                                Object hm = entry.getValue();
                                if (hm == null) continue;
                                Object beanType = hm.getClass().getMethod("getBeanType").invoke(hm);
                                Object beanObj = hm.getClass().getMethod("getBean").invoke(hm);
                                boolean matchType = beanType instanceof Class<?> && target.isAssignableFrom((Class<?>) beanType);
                                boolean matchBean = beanObj instanceof String && beanNameSet.contains(beanObj);
                                if (matchType || matchBean) {
                                    Object javaMethod = hm.getClass().getMethod("getMethod").invoke(hm);
                                    snapshots.add(new Object[]{entry.getKey(), beanObj, javaMethod});
                                }
                            }
                        }
                        List<Object[]> removed = new ArrayList<>();
                        try {
                            // 新增/删除方法后必须清掉 Spring 的方法与注解缓存，detectHandlerMethods 才能看到新方法。
                            clearSpringCaches(loader);
                            for (Object[] snap : snapshots) {
                                unregister.invoke(mapping, snap[0]);
                                removed.add(snap);
                            }
                            for (String beanName : beanNames) {
                                detect.invoke(mapping, beanName);
                            }
                            refreshed++;
                        } catch (Throwable detectError) {
                            anyFailed = true;
                            lastRouteError = rootMessage(detectError);
                            System.err.println("[Echo Agent] Route refresh failed for " + target.getName() + ": " + lastRouteError);
                            for (Object[] snap : removed) {
                                try {
                                    register.invoke(mapping, snap[0], snap[1], snap[2]);
                                } catch (Throwable rollbackError) {
                                    System.err.println("[Echo Agent] Route rollback failed: " + rootMessage(rollbackError));
                                }
                            }
                        }
                    }
                } catch (Throwable e) {
                    anyFailed = true;
                    lastRouteError = rootMessage(e);
                    System.err.println("[Echo Agent] Route refresh scan failed for " + target.getName() + ": " + lastRouteError);
                }
            }
            if (anyFailed) return -1;
            return refreshed;
        }

        static java.lang.reflect.Method findMappingMethod(Class<?> type, String name, Class<?> mappingType, Class<?>... trailingParams) {
            Class<?>[] exact = new Class<?>[trailingParams.length + 1];
            exact[0] = mappingType;
            System.arraycopy(trailingParams, 0, exact, 1, trailingParams.length);
            java.lang.reflect.Method method = findMethod(type, name, exact);
            if (method != null) return method;
            if (mappingType == Object.class) return null;
            Class<?>[] erased = exact.clone();
            erased[0] = Object.class;
            return findMethod(type, name, erased);
        }

        static void clearSpringCaches(ClassLoader loader) throws Exception {
            Class<?> reflectionUtils = Class.forName("org.springframework.util.ReflectionUtils", false, loader);
            reflectionUtils.getMethod("clearCache").invoke(null);
            try {
                Class<?> annotationUtils = Class.forName("org.springframework.core.annotation.AnnotationUtils", false, loader);
                annotationUtils.getMethod("clearCache").invoke(null);
            } catch (ClassNotFoundException ignored) {
                // 仅当目标 Spring 版本不存在 AnnotationUtils 时跳过注解缓存清理。
            } catch (NoSuchMethodException ignored) {
                // 旧版 Spring 没有 AnnotationUtils.clearCache 时仍保留 ReflectionUtils 缓存清理。
            }
        }

        private static java.lang.reflect.Method findMethod(Class<?> type, String name, Class<?>... params) {
            Class<?> cur = type;
            while (cur != null) {
                try {
                    return cur.getDeclaredMethod(name, params);
                } catch (NoSuchMethodException ignored) {
                    cur = cur.getSuperclass();
                }
            }
            return null;
        }

        private static boolean flushSingleObjectMapper(Object mapper) {
            boolean cleared = false;
            try {
                Object sp = readFieldRecursive(mapper, "_serializerProvider");
                Object sc = sp == null ? null : readFieldRecursive(sp, "_serializerCache");
                if (sc != null) {
                    sc.getClass().getMethod("flush").invoke(sc);
                    cleared = true;
                }
            } catch (Throwable ignored) {}
            try {
                Object dc = readFieldRecursive(mapper, "_deserializationContext");
                Object cache = dc == null ? null : readFieldRecursive(dc, "_cache");
                if (cache != null) {
                    cache.getClass().getMethod("flushCachedDeserializers").invoke(cache);
                    cleared = true;
                }
            } catch (Throwable ignored) {}
            return cleared;
        }
    }

    private static void collectAdminMBeanContexts(List<Object> contexts, List<String> diag) {
        javax.management.MBeanServer server = java.lang.management.ManagementFactory.getPlatformMBeanServer();
        try {
            java.util.Set<javax.management.ObjectName> adminNames =
                server.queryNames(new javax.management.ObjectName("org.springframework.boot:type=Admin,*"), null);
            addDiag(diag, adminNames != null && !adminNames.isEmpty() ? "SpringBoot Admin MBean present" : "SpringBoot Admin MBean absent");
        } catch (Throwable e) {
            addDiag(diag, "Admin MBean query " + e.getClass().getName());
        }
        try {
            Object mbs;
            try {
                mbs = readRequiredField(server, "mbsInterceptor");
            } catch (Throwable e) {
                addDiag(diag, "mbsInterceptor " + e.getClass().getName());
                return;
            }
            if (mbs == null) {
                addDiag(diag, "mbsInterceptor not found");
                return;
            }
            Object repo = readFieldRecursive(mbs, "repository");
            Object domainTb = readFieldRecursive(repo, "domainTb");
            if (!(domainTb instanceof Map)) return;
            for (Object domainVal : ((Map<?, ?>) domainTb).values()) {
                if (!(domainVal instanceof Map)) continue;
                for (Object named : ((Map<?, ?>) domainVal).values()) {
                    Object mbean = readFieldRecursive(named, "object");
                    Object resource = readFieldRecursive(mbean, "resource");
                    if (resource == null) continue;
                    String cls = resource.getClass().getName();
                    if (!cls.contains("SpringApplicationAdminMXBeanRegistrar")) continue;
                    Object ctx = readFieldRecursive(resource, "applicationContext");
                    if (ctx != null && !containsIdentity(contexts, ctx)) contexts.add(ctx);
                }
            }
        } catch (Throwable e) {
            addDiag(diag, "AdminMBean scan " + e.getClass().getName());
        }
    }

    private static void addDiag(List<String> diag, String entry) {
        if (!diag.contains(entry)) diag.add(entry);
    }

    private static Object readRequiredField(Object target, String name) throws Exception {
        Class<?> cur = target.getClass();
        while (cur != null) {
            try {
                java.lang.reflect.Field f = cur.getDeclaredField(name);
                f.setAccessible(true);
                return f.get(target);
            } catch (NoSuchFieldException ignored) {
                cur = cur.getSuperclass();
            }
        }
        return null;
    }

    private static Object readFieldRecursive(Object target, String name) {
        if (target == null) return null;
        Class<?> cur = target.getClass();
        while (cur != null) {
            try {
                java.lang.reflect.Field f = cur.getDeclaredField(name);
                f.setAccessible(true);
                return f.get(target);
            } catch (Throwable ignored) {
                cur = cur.getSuperclass();
            }
        }
        return null;
    }

    private static boolean containsIdentity(List<Object> list, Object value) {
        for (Object item : list) if (item == value) return true;
        return false;
    }

    static String rootMessage(Throwable error) {
        Throwable current = error;
        while (current instanceof java.lang.reflect.InvocationTargetException && current.getCause() != null) current = current.getCause();
        return String.valueOf(current);
    }
}

/**
 * Lightweight, zero-dependency MyBatis Mapper XML reloader via reflection.
 * Triggered on refresh requests; safe no-op if MyBatis is absent.
 */
final class MyBatisXmlReloader {
    static final class Result {
        int reloaded;
        int failed;
        int restartRequired;
        int skipped;
        final List<String> errors = new ArrayList<>();
    }

    private static final class XmlInfo {
        String namespace;
        String unsupportedFeature;
    }

    /** 每个 Configuration 只记录上次成功重载的内容哈希；首次刷新见到资源即重载，避免只记 mtime 基线跳过第一次修改。 */
    private static final Map<Object, Map<String, String>> SUCCESS_HASHES =
        Collections.synchronizedMap(new WeakHashMap<Object, Map<String, String>>());

    static Result reloadChanged(Object ctx) throws Exception {
        Result result = new Result();
        ClassLoader loader = ctx.getClass().getClassLoader();
        Class<?> factoryType;
        Class<?> xmlBuilderType;
        try {
            factoryType = Class.forName("org.apache.ibatis.session.SqlSessionFactory", false, loader);
            xmlBuilderType = Class.forName("org.apache.ibatis.builder.xml.XMLMapperBuilder", false, loader);
        } catch (Throwable missing) {
            return result;
        }
        Object raw = ctx.getClass().getMethod("getBeansOfType", Class.class).invoke(ctx, factoryType);
        if (!(raw instanceof Map)) return result;
        Map<?, ?> factories = (Map<?, ?>) raw;
        for (Object factory : factories.values()) {
            if (factory == null) continue;
            Object config = factory.getClass().getMethod("getConfiguration").invoke(factory);
            if (config == null) continue;
            java.lang.reflect.Field loadedField = findField(config.getClass(), "loadedResources");
            if (loadedField == null) continue;
            loadedField.setAccessible(true);
            Object loadedObj = loadedField.get(config);
            if (!(loadedObj instanceof Set)) continue;
            @SuppressWarnings("unchecked")
            Set<String> loaded = (Set<String>) loadedObj;
            List<String> snapshot = new ArrayList<>(loaded);
            for (String resource : snapshot) {
                if (resource == null) continue;
                String trimmed = resource.trim();
                if (trimmed.startsWith("namespace:") || trimmed.startsWith("interface ")) continue;
                if (!trimmed.toLowerCase(Locale.ROOT).contains(".xml")) continue;
                if (isNonLocalResource(trimmed)) {
                    // jar/classpath 等非本地资源无法映射为本地文件，存在本身不代表内容被修改；
                    // 只计入 skipped 并在回执中明确提示，绝不置 pending_restart 或杀停服务。
                    result.skipped++;
                    continue;
                }
                Path xmlPath = resolveFileResource(trimmed);
                if (xmlPath == null) {
                    // 其他无法映射为本地文件的资源同样只跳过，不当作修改。
                    result.skipped++;
                    continue;
                }
                if (!Files.isRegularFile(xmlPath)) {
                    String reason = "file not found; restart required if the mapper location moved";
                    System.err.println("[Echo Agent] Failed to reload MyBatis XML " + xmlPath + ": " + reason);
                    result.failed++;
                    result.errors.add("MyBatis XML reload failed (" + trimmed + "): " + reason);
                    continue;
                }
                byte[] bytes;
                try { bytes = Files.readAllBytes(xmlPath); }
                catch (IOException e) {
                    String reason = SpringRefresher.rootMessage(e);
                    System.err.println("[Echo Agent] Failed to reload MyBatis XML " + xmlPath + ": " + reason);
                    result.failed++;
                    result.errors.add("MyBatis XML reload failed (" + trimmed + "): " + reason);
                    continue;
                }
                String hash = sha256Hex(bytes);
                Map<String, String> hashes = hashesFor(config);
                String previous = hashes.get(resource);
                if (previous != null && previous.equals(hash)) continue;
                XmlInfo info;
                try {
                    info = inspectXml(bytes);
                } catch (Throwable e) {
                    String reason = "Invalid XML: " + SpringRefresher.rootMessage(e);
                    System.err.println("[Echo Agent] Failed to reload MyBatis XML " + xmlPath + ": " + reason);
                    result.failed++;
                    result.errors.add("MyBatis XML reload failed (" + trimmed + "): " + reason);
                    continue;
                }
                if (info.unsupportedFeature != null) {
                    String reason = "unsupported complex mapper feature <" + info.unsupportedFeature + ">; restart required";
                    System.err.println("[Echo Agent] Restart required for MyBatis XML " + xmlPath + ": " + reason);
                    result.restartRequired++;
                    result.errors.add("MyBatis XML restart required (" + trimmed + "): " + reason);
                    continue;
                }
                try {
                    reloadOne(config, loaded, resource, bytes, info.namespace, xmlBuilderType, loader);
                    hashes.put(resource, hash);
                    System.out.println("[Echo Agent] Reloaded MyBatis XML: " + xmlPath);
                    result.reloaded++;
                } catch (Throwable e) {
                    String reason = SpringRefresher.rootMessage(e);
                    System.err.println("[Echo Agent] Failed to reload MyBatis XML " + xmlPath + ": " + reason);
                    result.failed++;
                    result.errors.add("MyBatis XML reload failed (" + trimmed + "): " + reason);
                }
            }
        }
        return result;
    }

    private static void reloadOne(Object config, Set<String> loaded, String resource, byte[] bytes,
                                  String newNamespace, Class<?> xmlBuilderType, ClassLoader loader) throws Exception {
        Map<?, ?> rawMapped = (Map<?, ?>) getRequiredField(config, "mappedStatements");
        Map<?, ?> rawResultMaps = (Map<?, ?>) getRequiredField(config, "resultMaps");
        Map<?, ?> rawParameterMaps = (Map<?, ?>) getRequiredField(config, "parameterMaps");
        Map<?, ?> rawSqlFragments = (Map<?, ?>) getRequiredField(config, "sqlFragments");
        Map<?, ?> rawKeyGenerators = (Map<?, ?>) getRequiredField(config, "keyGenerators");
        Map<Object, Object> snapMapped = copyMap(rawMapped);
        Map<Object, Object> snapResultMaps = copyMap(rawResultMaps);
        Map<Object, Object> snapParameterMaps = copyMap(rawParameterMaps);
        Map<Object, Object> snapSqlFragments = copyMap(rawSqlFragments);
        Map<Object, Object> snapKeyGenerators = copyMap(rawKeyGenerators);
        Set<String> snapLoaded = new HashSet<String>(loaded);
        List<Object> snapIncompleteStatements = copyCollection(getRequiredField(config, "incompleteStatements"));
        List<Object> snapIncompleteCacheRefs = copyCollection(getRequiredField(config, "incompleteCacheRefs"));
        List<Object> snapIncompleteResultMaps = copyCollection(getRequiredField(config, "incompleteResultMaps"));
        List<Object> snapIncompleteMethods = copyCollection(getRequiredField(config, "incompleteMethods"));
        Object mapperRegistry = findFieldValue(config, "mapperRegistry");
        Map<?, ?> knownMappers = mapperRegistry == null ? null : castMap(findFieldValue(mapperRegistry, "knownMappers"));
        Map<Object, Object> snapKnownMappers = knownMappers == null ? null : copyMap(knownMappers);
        try {
            Class<?> msType = Class.forName("org.apache.ibatis.mapping.MappedStatement", false, loader);
            java.lang.reflect.Method getResource = msType.getMethod("getResource");
            java.lang.reflect.Method getId = msType.getMethod("getId");
            Set<String> oldNamespaces = new LinkedHashSet<String>();
            for (Object value : rawMapped.values()) {
                if (!msType.isInstance(value)) continue;
                if (!resource.equals(getResource.invoke(value))) continue;
                String id = String.valueOf(getId.invoke(value));
                int cut = id.lastIndexOf('.');
                if (cut > 0) oldNamespaces.add(id.substring(0, cut));
            }
            if (newNamespace != null && !newNamespace.isEmpty()) oldNamespaces.add(newNamespace);
            Set<String> ownedStatementKeys = new HashSet<String>();
            for (Map.Entry<?, ?> entry : rawMapped.entrySet()) {
                Object key = entry.getKey();
                Object value = entry.getValue();
                if (!(key instanceof String) || !((String) key).contains(".")) continue;
                if (msType.isInstance(value) && resource.equals(getResource.invoke(value))) ownedStatementKeys.add((String) key);
            }
            removeStrictEntries(rawMapped, ownedStatementKeys);
            for (Map<?, ?> map : new Map[]{rawResultMaps, rawParameterMaps, rawSqlFragments, rawKeyGenerators}) {
                Set<String> keys = new HashSet<String>();
                for (Object key : new ArrayList<Object>(map.keySet())) {
                    if (!(key instanceof String)) continue;
                    String text = (String) key;
                    if (!text.contains(".")) continue;
                    for (String namespace : oldNamespaces) {
                        if (text.startsWith(namespace + ".")) { keys.add(text); break; }
                    }
                }
                removeStrictEntries(map, keys);
            }
            loaded.remove(resource);
            try (java.io.InputStream in = new java.io.ByteArrayInputStream(bytes)) {
                java.lang.reflect.Method getSqlFragments = config.getClass().getMethod("getSqlFragments");
                Object fragments = getSqlFragments.invoke(config);
                java.lang.reflect.Constructor<?> ctor = xmlBuilderType.getConstructor(
                    java.io.InputStream.class,
                    Class.forName("org.apache.ibatis.session.Configuration", false, loader),
                    String.class,
                    Map.class
                );
                Object builder = ctor.newInstance(in, config, resource, fragments);
                xmlBuilderType.getMethod("parse").invoke(builder);
            }
            if (!loaded.contains(resource)) throw new IllegalStateException("MyBatis did not mark the mapper resource as loaded");
        } catch (Throwable failure) {
            restoreStrictMap(rawMapped, snapMapped);
            restoreStrictMap(rawResultMaps, snapResultMaps);
            restoreStrictMap(rawParameterMaps, snapParameterMaps);
            restoreStrictMap(rawSqlFragments, snapSqlFragments);
            restoreStrictMap(rawKeyGenerators, snapKeyGenerators);
            loaded.clear();
            loaded.addAll(snapLoaded);
            restoreCollection(getRequiredField(config, "incompleteStatements"), snapIncompleteStatements);
            restoreCollection(getRequiredField(config, "incompleteCacheRefs"), snapIncompleteCacheRefs);
            restoreCollection(getRequiredField(config, "incompleteResultMaps"), snapIncompleteResultMaps);
            restoreCollection(getRequiredField(config, "incompleteMethods"), snapIncompleteMethods);
            if (knownMappers != null && snapKnownMappers != null) {
                Map rawKnown = knownMappers;
                rawKnown.clear();
                rawKnown.putAll(snapKnownMappers);
            }
            throw failure instanceof Exception ? (Exception) failure : new RuntimeException(failure);
        }
    }

    private static XmlInfo inspectXml(byte[] bytes) throws Exception {
        javax.xml.parsers.DocumentBuilderFactory factory = javax.xml.parsers.DocumentBuilderFactory.newInstance();
        factory.setNamespaceAware(true);
        factory.setValidating(false);
        try { factory.setFeature("http://apache.org/xml/features/nonvalidating/load-external-dtd", false); } catch (Exception ignored) { }
        try { factory.setFeature("http://xml.org/sax/features/external-general-entities", false); } catch (Exception ignored) { }
        try { factory.setFeature("http://xml.org/sax/features/external-parameter-entities", false); } catch (Exception ignored) { }
        javax.xml.parsers.DocumentBuilder builder = factory.newDocumentBuilder();
        builder.setEntityResolver(new org.xml.sax.EntityResolver() {
            @Override public org.xml.sax.InputSource resolveEntity(String publicId, String systemId) {
                return new org.xml.sax.InputSource(new java.io.StringReader(""));
            }
        });
        builder.setErrorHandler(new org.xml.sax.helpers.DefaultHandler());
        org.w3c.dom.Document document = builder.parse(new java.io.ByteArrayInputStream(bytes));
        org.w3c.dom.Element root = document.getDocumentElement();
        if (root == null) throw new IllegalArgumentException("empty XML document");
        String rootName = root.getLocalName() != null ? root.getLocalName() : root.getNodeName();
        if (!"mapper".equals(rootName)) throw new IllegalArgumentException("root element must be <mapper>, got <" + rootName + ">");
        String namespace = root.getAttribute("namespace");
        if (namespace == null || namespace.trim().isEmpty()) throw new IllegalArgumentException("mapper namespace is empty");
        XmlInfo info = new XmlInfo();
        info.namespace = namespace.trim();
        org.w3c.dom.NodeList children = root.getChildNodes();
        for (int i = 0; i < children.getLength(); i++) {
            org.w3c.dom.Node child = children.item(i);
            if (child.getNodeType() != org.w3c.dom.Node.ELEMENT_NODE) continue;
            String name = child.getLocalName() != null ? child.getLocalName() : child.getNodeName();
            if ("cache".equals(name) || "cache-ref".equals(name)) {
                info.unsupportedFeature = name;
                break;
            }
        }
        return info;
    }

    private static Map<String, String> hashesFor(Object config) {
        synchronized (SUCCESS_HASHES) {
            Map<String, String> hashes = SUCCESS_HASHES.get(config);
            if (hashes == null) {
                hashes = new HashMap<String, String>();
                SUCCESS_HASHES.put(config, hashes);
            }
            return hashes;
        }
    }

    private static String sha256Hex(byte[] bytes) throws Exception {
        byte[] digest = MessageDigest.getInstance("SHA-256").digest(bytes);
        StringBuilder out = new StringBuilder(digest.length * 2);
        for (byte b : digest) out.append(String.format("%02x", b & 0xff));
        return out.toString();
    }

    private static void removeStrictEntries(Map<?, ?> map, Set<String> fullKeys) {
        if (fullKeys.isEmpty()) return;
        @SuppressWarnings("unchecked")
        Map<Object, Object> raw = (Map<Object, Object>) map;
        Set<String> affectedShorts = new HashSet<String>();
        for (String key : fullKeys) {
            raw.remove(key);
            int cut = key.lastIndexOf('.');
            if (cut >= 0 && cut + 1 < key.length()) affectedShorts.add(key.substring(cut + 1));
        }
        for (String shortName : affectedShorts) {
            raw.remove(shortName);
            List<Object> remaining = new ArrayList<Object>();
            for (Map.Entry<Object, Object> entry : new ArrayList<Map.Entry<Object, Object>>(raw.entrySet())) {
                Object key = entry.getKey();
                Object value = entry.getValue();
                if (!(key instanceof String)) continue;
                String text = (String) key;
                int cut = text.lastIndexOf('.');
                if (cut < 0 || cut + 1 >= text.length()) continue;
                if (!shortName.equals(text.substring(cut + 1))) continue;
                if (value == null || value.getClass().getSimpleName().equals("Ambiguity")) continue;
                remaining.add(value);
            }
            if (remaining.size() == 1) raw.put(shortName, remaining.get(0));
            else if (remaining.size() > 1) raw.put(shortName, ambiguity(shortName));
        }
    }

    private static Object ambiguity(String subject) {
        try {
            Class<?> type = Class.forName("org.apache.ibatis.session.Configuration$StrictMap$Ambiguity");
            return type.getConstructor(String.class).newInstance(subject);
        } catch (Throwable e) {
            return subject;
        }
    }

    private static void restoreStrictMap(Map<?, ?> map, Map<Object, Object> snapshot) {
        @SuppressWarnings("unchecked")
        Map<Object, Object> raw = (Map<Object, Object>) map;
        raw.clear();
        for (Map.Entry<Object, Object> entry : snapshot.entrySet()) {
            Object key = entry.getKey();
            if (key instanceof String && ((String) key).contains(".")) raw.put(key, entry.getValue());
        }
        for (Map.Entry<Object, Object> entry : snapshot.entrySet()) {
            Object key = entry.getKey();
            if (key instanceof String && !((String) key).contains(".") && !raw.containsKey(key)) raw.put(key, entry.getValue());
        }
    }

    private static Map<Object, Object> copyMap(Map<?, ?> map) {
        Map<Object, Object> out = new LinkedHashMap<Object, Object>();
        for (Map.Entry<?, ?> entry : map.entrySet()) out.put(entry.getKey(), entry.getValue());
        return out;
    }

    private static Map<?, ?> castMap(Object value) {
        return value instanceof Map ? (Map<?, ?>) value : null;
    }

    private static List<Object> copyCollection(Object value) {
        List<Object> out = new ArrayList<Object>();
        if (value instanceof Collection) out.addAll((Collection<?>) value);
        return out;
    }

    private static void restoreCollection(Object value, List<Object> snapshot) {
        if (!(value instanceof Collection)) return;
        Collection raw = (Collection) value;
        raw.clear();
        raw.addAll(snapshot);
    }

    private static Object getRequiredField(Object target, String name) throws Exception {
        Object value = findFieldValue(target, name);
        if (value == null) throw new IllegalStateException("MyBatis Configuration field not found: " + name);
        return value;
    }

    private static Object findFieldValue(Object target, String name) {
        if (target == null) return null;
        java.lang.reflect.Field field = findField(target.getClass(), name);
        if (field == null) return null;
        try {
            field.setAccessible(true);
            return field.get(target);
        } catch (Throwable e) {
            return null;
        }
    }

    private static java.lang.reflect.Field findField(Class<?> type, String name) {
        Class<?> cur = type;
        while (cur != null) {
            try { return cur.getDeclaredField(name); }
            catch (NoSuchFieldException ignored) { cur = cur.getSuperclass(); }
        }
        return null;
    }

    private static Path resolveFileResource(String resource) {
        String s = resource.trim();
        String lower = s.toLowerCase(Locale.ROOT);
        if (lower.startsWith("jar:") || lower.startsWith("zip:") || lower.startsWith("classpath:")
            || lower.startsWith("class path resource") || lower.contains("!/")
            || lower.startsWith("url [jar:") || lower.startsWith("url [zip:")) {
            return null;
        }
        boolean bracketed = false;
        if (s.startsWith("URL [") && s.endsWith("]")) {
            s = s.substring(5, s.length() - 1).trim();
            bracketed = true;
        }
        if (s.startsWith("file [") && s.endsWith("]")) {
            s = s.substring(6, s.length() - 1).trim();
            bracketed = true;
        }
        if (s.startsWith("file:")) {
            try { return Paths.get(java.net.URI.create(s)).toAbsolutePath().normalize(); }
            catch (Exception ignored) {
                try {
                    String rest = s.substring(5);
                    if (rest.startsWith("//")) rest = rest.substring(2);
                    if (rest.length() > 2 && rest.charAt(0) == '/' && Character.isLetter(rest.charAt(1)) && rest.charAt(2) == ':') rest = rest.substring(1);
                    return Paths.get(rest).toAbsolutePath().normalize();
                } catch (Exception ignoredAgain) { return null; }
            }
        }
        if (s.contains(" [") || s.startsWith("class path resource")) return null;
        if (bracketed) {
            try { return Paths.get(s).toAbsolutePath().normalize(); }
            catch (Exception ignored) { return null; }
        }
        try {
            Path path = Paths.get(s);
            if (!path.isAbsolute()) return null;
            return path.normalize();
        }
        catch (Exception ignored) { return null; }
    }

    private static boolean isNonLocalResource(String resource) {
        String lower = resource.trim().toLowerCase(Locale.ROOT);
        return lower.startsWith("jar:") || lower.startsWith("zip:") || lower.startsWith("classpath:")
            || lower.startsWith("class path resource") || lower.startsWith("url [jar:")
            || lower.startsWith("url [zip:") || lower.contains("!/");
    }
}
