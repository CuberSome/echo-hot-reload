package dev.echo.agent;

import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.io.PrintStream;
import java.net.URI;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.Charset;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.ServiceLoader;
import java.util.Set;
import java.util.jar.JarFile;
import javax.annotation.processing.Processor;
import javax.tools.Diagnostic;
import javax.tools.DiagnosticCollector;
import javax.tools.FileObject;
import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.ForwardingJavaFileManager;
import javax.tools.SimpleJavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.StandardLocation;
import javax.tools.ToolProvider;

/**
 * 常驻增量 javac 入口：由插件用项目独立 JDK 的 java 通过 stdin/stdout 驱动，
 * 不开放网络、不监听项目目录中的指令文件。请求按序号匹配，编译诊断写 stderr，
 * stdout 只输出行协议结果；参数完全一致且 classpath jar 未变化时复用
 * StandardJavaFileManager，保留默认注解处理；参数变化、jar 变化、错误恢复失败或
 * 遇到不支持的参数时关闭复用并回退 ToolProvider.getSystemJavaCompiler().run
 * 读取已有 javac @argfile，不在业务 JVM 内编译。
 */
public final class EchoCompiler {
    private static final String READY = "@@ECHO-JAVAC-READY@@";
    private static final String RESULT = "@@ECHO-JAVAC-RESULT@@";
    private static final String UNAVAILABLE = "@@ECHO-JAVAC-UNAVAILABLE@@";
    private static final String WARMUP_FLAG = "--warmup";
    private static final String WARMUP_ARGFILE_FLAG = "--warmup-argfile";
    private static final String PROCESSOR_SERVICE = "META-INF/services/javax.annotation.processing.Processor";

    private static final Set<String> VALUE_OPTIONS = new HashSet<String>(Arrays.asList(
            "-cp", "-classpath", "--class-path",
            "-sourcepath", "--source-path",
            "-processorpath", "--processor-path", "-processor",
            "-d", "-s", "-h",
            "-encoding", "-source", "-target", "--release",
            "-bootclasspath", "-extdirs", "-implicit",
            "-Xmaxerrs", "-Xmaxwarns", "-Xplugin",
            "--module-path", "-p", "--upgrade-module-path",
            "--module-source-path", "--system",
            "--add-modules", "--limit-modules", "--add-exports", "--add-reads",
            "--add-opens", "--patch-module", "--module-version",
            "--default-module-for-created-files"
    ));

    private static final Set<String> PATH_OPTIONS = new HashSet<String>(Arrays.asList(
            "-cp", "-classpath", "--class-path",
            "-sourcepath", "--source-path",
            "-processorpath", "--processor-path",
            "-bootclasspath", "-extdirs",
            "--module-path", "-p", "--upgrade-module-path", "--module-source-path", "--system"
    ));

    /** 复用的文件管理器只缓存同一项目同一组参数的 classpath 容器。 */
    private static StandardJavaFileManager cachedManager;
    private static String cachedOptions;
    private static String cachedClasspathStamp;
    /** 复用的注解处理器类加载器与处理器类型（每轮重新实例化，避免状态串扰与 Metaspace 反复重建）。 */
    private static URLClassLoader cachedApLoader;
    private static List<Class<? extends Processor>> cachedProcessorClasses;
    private static boolean cachedApReady;
    /** classpath 条目原始文本到规范化路径的进程级缓存，避免每轮重复 canonicalize；文件依赖仍每轮检查。 */
    private static final Map<String, String> canonicalPathCache = new HashMap<String, String>();

    private EchoCompiler() { }

    /** 预热输出全部丢弃到内存，绝不写入磁盘或项目目录。 */
    private static final class DiscardClassFile extends SimpleJavaFileObject {
        DiscardClassFile(URI uri) {
            super(uri, Kind.CLASS);
        }

        @Override
        public OutputStream openOutputStream() {
            return new ByteArrayOutputStream();
        }
    }

    /** 预热虚拟源码只存在于内存，不读取项目文件。 */
    private static final class WarmupSource extends SimpleJavaFileObject {
        WarmupSource() {
            super(URI.create("string:///EchoCompilerWarmup.java"), Kind.SOURCE);
        }

        @Override
        public CharSequence getCharContent(boolean ignoreEncodingErrors) {
            return "final class EchoCompilerWarmup { int add(int a, int b) { return a + b; } }";
        }
    }

    /**
     * 预热专用文件管理器：查询转发给独立的 StandardJavaFileManager，
     * 编译产物输出一律接管到内存丢弃，不复用也不污染常驻编译缓存管理器。
     */
    private static final class IsolatedWarmupFileManager
            extends ForwardingJavaFileManager<StandardJavaFileManager> {
        IsolatedWarmupFileManager(StandardJavaFileManager base) {
            super(base);
        }

        @Override
        public JavaFileObject getJavaFileForOutput(Location location, String className,
                JavaFileObject.Kind kind, FileObject sibling) {
            return new DiscardClassFile(URI.create("mem:///warmup/" + className.replace('.', '/') + ".class"));
        }

        @Override
        public FileObject getFileForOutput(Location location, String packageName,
                String relativeName, FileObject sibling) {
            int hash = relativeName == null ? 0 : relativeName.hashCode();
            return new DiscardClassFile(URI.create("mem:///warmup/" + Integer.toHexString(hash) + ".class"));
        }
    }

    /**
     * 一次极小纯内存 javac 预热：隔离文件管理器、空 classpath、-proc:none，
     * 不加载项目源码/处理器、不落盘输出；失败仅写简短 stderr，不产生 seq/结果行。
     */
    private static void warmup(JavaCompiler compiler) {
        StandardJavaFileManager base = null;
        try {
            base = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8);
            if (base == null) {
                System.err.println("[EchoCompiler] Warmup skipped: standard file manager unavailable");
                return;
            }
            // 显式清空 classpath；-classpath "" 会解析为当前工作目录，导致预热扫描项目文件。
            base.setLocation(StandardLocation.CLASS_PATH, Collections.<File>emptyList());
            IsolatedWarmupFileManager isolated = new IsolatedWarmupFileManager(base);
            DiagnosticCollector<JavaFileObject> diagnostics = new DiagnosticCollector<JavaFileObject>();
            List<String> options = Collections.singletonList("-proc:none");
            JavaCompiler.CompilationTask task = compiler.getTask(
                    null,
                    isolated,
                    diagnostics,
                    options,
                    null,
                    Collections.singletonList(new WarmupSource()));
            if (!Boolean.TRUE.equals(task.call())) {
                System.err.println("[EchoCompiler] Warmup compilation failed");
            }
        } catch (Throwable failure) {
            // 预热失败只写 stderr，不得阻塞真实编译请求，也不输出任何协议响应。
            System.err.println("[EchoCompiler] Warmup failed: " + failure);
        } finally {
            if (base != null) {
                try {
                    base.close();
                } catch (IOException ignored) {
                    // 预热资源释放失败不影响后续真实编译。
                }
            }
        }
    }

    private static final class CompileOutcome {
        final int exit;
        final long javacMs;
        final boolean reused;

        CompileOutcome(int exit, long javacMs, boolean reused) {
            this.exit = exit;
            this.javacMs = javacMs;
            this.reused = reused;
        }
    }

    private static long elapsedMs(long startedNanos) {
        long elapsed = (System.nanoTime() - startedNanos) / 1_000_000L;
        return elapsed < 0L ? 0L : elapsed;
    }

    private static final class ParsedArgs {
        final List<String> options;
        final List<String> sources;
        final List<String> pathValues;

        ParsedArgs(List<String> options, List<String> sources, List<String> pathValues) {
            this.options = options;
            this.sources = sources;
            this.pathValues = pathValues;
        }
    }

    /** 与 javac @argfile 的 CommandLine.Tokenizer 保持一致的空白/引号/反斜杠/注释解析。 */
    private static List<String> tokenizeArgfile(String text) {
        List<String> tokens = new ArrayList<String>();
        int i = 0;
        int n = text.length();
        if (n > 0 && text.charAt(0) == '\uFEFF') {
            i = 1;
        }
        while (true) {
            while (i < n) {
                char c = text.charAt(i);
                if (c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f') {
                    i++;
                    continue;
                }
                if (c == '#') {
                    i++;
                    while (i < n && text.charAt(i) != '\n' && text.charAt(i) != '\r') {
                        i++;
                    }
                    continue;
                }
                break;
            }
            if (i >= n) {
                break;
            }
            StringBuilder sb = new StringBuilder();
            char quote = 0;
            while (i < n) {
                char c = text.charAt(i);
                if (c == ' ' || c == '\t' || c == '\f') {
                    if (quote == 0) {
                        i++;
                        break;
                    }
                    sb.append(c);
                    i++;
                } else if (c == '\n' || c == '\r') {
                    i++;
                    break;
                } else if (c == '\'' || c == '"') {
                    if (quote == 0) {
                        quote = c;
                    } else if (quote == c) {
                        quote = 0;
                    } else {
                        sb.append(c);
                    }
                    i++;
                } else if (c == '\\') {
                    if (quote != 0) {
                        i++;
                        if (i >= n) {
                            break;
                        }
                        char escaped = text.charAt(i);
                        if (escaped == '\n' || escaped == '\r') {
                            while (i < n) {
                                char w = text.charAt(i);
                                if (w == ' ' || w == '\n' || w == '\r' || w == '\t' || w == '\f') {
                                    i++;
                                } else {
                                    break;
                                }
                            }
                            continue;
                        }
                        if (escaped == 'n') {
                            sb.append('\n');
                        } else if (escaped == 'r') {
                            sb.append('\r');
                        } else if (escaped == 't') {
                            sb.append('\t');
                        } else if (escaped == 'f') {
                            sb.append('\f');
                        } else {
                            sb.append(escaped);
                        }
                        i++;
                    } else {
                        sb.append(c);
                        i++;
                    }
                } else {
                    sb.append(c);
                    i++;
                }
            }
            tokens.add(sb.toString());
        }
        return tokens;
    }

    private static boolean isFlagOption(String token) {
        if (token.startsWith("-g:") || token.startsWith("-Xlint:") || token.startsWith("-Xprefer:")
                || token.startsWith("-Xdiags:") || token.startsWith("-implicit:")
                || token.startsWith("-Xdoclint") || token.startsWith("-A")) {
            return true;
        }
        return token.equals("-g") || token.equals("-nowarn") || token.equals("-verbose")
                || token.equals("-deprecation") || token.equals("-werror")
                || token.equals("-parameters") || token.equals("-Xlint")
                || token.equals("-proc:only") || token.equals("-proc:none")
                || token.equals("-XDsuppressNotes") || token.equals("-XDrawDiagnostics")
                || token.equals("-Xprint") || token.equals("-XprintProcessorInfo")
                || token.equals("-XprintRounds");
    }

    /** 解析失败或遇到未支持选项时返回 null，由调用方回退原 compiler.run。 */
    private static ParsedArgs parseArgs(List<String> tokens) {
        List<String> options = new ArrayList<String>();
        List<String> sources = new ArrayList<String>();
        List<String> pathValues = new ArrayList<String>();
        for (int i = 0; i < tokens.size(); i++) {
            String token = tokens.get(i);
            if (token.isEmpty()) {
                continue;
            }
            if (token.charAt(0) == '@') {
                return null;
            }
            if (!token.startsWith("-") || token.equals("-")) {
                sources.add(token);
                continue;
            }
            if (VALUE_OPTIONS.contains(token)) {
                if (i + 1 >= tokens.size()) {
                    return null;
                }
                String value = tokens.get(++i);
                options.add(token);
                options.add(value);
                if (PATH_OPTIONS.contains(token)) {
                    pathValues.add(value);
                }
            } else if (isFlagOption(token)) {
                options.add(token);
            } else {
                return null;
            }
        }
        if (sources.isEmpty()) {
            return null;
        }
        return new ParsedArgs(options, sources, pathValues);
    }

    private static String pathIdentity(String entry) {
        if (entry == null || entry.isEmpty()) {
            return "<empty>";
        }
        File file = new File(entry);
        String canonical = canonicalPathCache.get(entry);
        if (canonical == null) {
            try {
                canonical = file.getCanonicalPath();
            } catch (IOException failure) {
                canonical = file.getAbsolutePath();
            }
            canonicalPathCache.put(entry, canonical);
        }
        if (file.isFile()) {
            return "F:" + canonical + ":" + file.length() + ":" + file.lastModified();
        }
        if (file.isDirectory()) {
            // 目录 classpath 每次任务由 javac 重新列目录，不被 ArchiveContainer 缓存；
            // 不记录目录修改时间，避免本轮写 target/classes 导致下一轮被迫丢弃复用管理器。
            return "D:" + canonical;
        }
        return "M:" + canonical;
    }

    private static String classpathStamp(List<String> pathValues) {
        StringBuilder sb = new StringBuilder();
        for (String value : pathValues) {
            String[] entries = value.split(java.util.regex.Pattern.quote(File.pathSeparator), -1);
            for (String entry : entries) {
                sb.append(pathIdentity(entry)).append('\n');
            }
        }
        return sb.toString();
    }

    private static void closeCachedManager() {
        if (cachedManager != null) {
            try {
                cachedManager.close();
            } catch (IOException ignored) {
                // 释放失败不影响下一次重新创建管理器。
            }
        }
        if (cachedApLoader != null) {
            try {
                cachedApLoader.close();
            } catch (IOException ignored) {
                // 类加载器释放失败不影响下一次重建。
            }
        }
        cachedManager = null;
        cachedOptions = null;
        cachedClasspathStamp = null;
        cachedApLoader = null;
        cachedProcessorClasses = null;
        cachedApReady = false;
        if (canonicalPathCache.size() > 4096) {
            canonicalPathCache.clear();
        }
    }

    private static boolean shouldUseCachedProcessors(List<String> options) {
        for (int i = 0; i < options.size(); i++) {
            String opt = options.get(i);
            if ("-proc:none".equals(opt) || "-proc:only".equals(opt)
                    || "-processor".equals(opt) || "-processorpath".equals(opt)
                    || "--processor-path".equals(opt)) {
                return false;
            }
        }
        return true;
    }

    private static List<File> findProcessorEntries(List<String> pathValues) {
        List<File> found = new ArrayList<File>();
        Set<String> seen = new HashSet<String>();
        for (String value : pathValues) {
            String[] entries = value.split(java.util.regex.Pattern.quote(File.pathSeparator), -1);
            for (String entry : entries) {
                if (entry == null || entry.isEmpty()) {
                    continue;
                }
                File file = new File(entry);
                String key = canonicalPathCache.get(entry);
                if (key == null) {
                    key = file.getAbsolutePath();
                }
                if (!seen.add(key)) {
                    continue;
                }
                if (file.isFile() && file.getName().endsWith(".jar")) {
                    JarFile jar = null;
                    try {
                        jar = new JarFile(file);
                        if (jar.getJarEntry(PROCESSOR_SERVICE) != null) {
                            found.add(file);
                        }
                    } catch (IOException ignored) {
                        // 损坏或无权限的 JAR 交由标准 javac 处理。
                    } finally {
                        if (jar != null) {
                            try {
                                jar.close();
                            } catch (IOException ignored) {
                            }
                        }
                    }
                } else if (file.isDirectory()) {
                    if (new File(file, PROCESSOR_SERVICE).isFile()) {
                        found.add(file);
                    }
                }
            }
        }
        return found;
    }

    private static void ensureProcessorCache(JavaCompiler compiler, List<String> pathValues) {
        if (cachedApReady) {
            return;
        }
        URLClassLoader loader = null;
        try {
            List<File> apEntries = findProcessorEntries(pathValues);
            List<Class<? extends Processor>> classes = new ArrayList<Class<? extends Processor>>();
            if (!apEntries.isEmpty()) {
                URL[] urls = new URL[apEntries.size()];
                for (int i = 0; i < apEntries.size(); i++) {
                    urls[i] = apEntries.get(i).toURI().toURL();
                }
                loader = new URLClassLoader(urls, compiler.getClass().getClassLoader());
                for (Processor processor : ServiceLoader.load(Processor.class, loader)) {
                    classes.add(processor.getClass());
                }
            }
            cachedApLoader = loader;
            cachedProcessorClasses = classes;
            cachedApReady = true;
            loader = null;
        } catch (Throwable failure) {
            System.err.println("[EchoCompiler] AP cache disabled, falling back to default discovery: " + failure);
            cachedApLoader = null;
            cachedProcessorClasses = null;
            cachedApReady = false;
        } finally {
            if (loader != null) {
                try {
                    loader.close();
                } catch (IOException ignored) {
                }
            }
        }
    }

    private static List<Processor> instantiateCachedProcessors() {
        if (!cachedApReady || cachedProcessorClasses == null) {
            return null;
        }
        List<Processor> instances = new ArrayList<Processor>(cachedProcessorClasses.size());
        try {
            for (Class<? extends Processor> cls : cachedProcessorClasses) {
                instances.add(cls.getDeclaredConstructor().newInstance());
            }
            return instances;
        } catch (Throwable failure) {
            System.err.println("[EchoCompiler] AP instantiation failed, falling back to default discovery: " + failure);
            return null;
        }
    }

    /**
     * 预热阶段按已有 argfile 提前构建文件管理器与注解处理器类加载器缓存，
     * 使用隔离内存管理器运行极小虚拟源码，绝不读取用户源码或写入任何磁盘文件。
     */
    private static void warmupFromArgfile(JavaCompiler compiler, String argfile) {
        if (argfile == null || argfile.isEmpty()) {
            return;
        }
        List<String> tokens;
        try {
            byte[] bytes = Files.readAllBytes(Paths.get(argfile));
            tokens = tokenizeArgfile(new String(bytes, Charset.defaultCharset()));
        } catch (Throwable failure) {
            return;
        }
        ParsedArgs parsed = parseArgs(tokens);
        if (parsed == null) {
            return;
        }
        try {
            String options = parsed.options.toString();
            String stamp = classpathStamp(parsed.pathValues);
            closeCachedManager();
            StandardJavaFileManager manager = compiler.getStandardFileManager(null, null, null);
            if (manager == null) {
                return;
            }
            cachedManager = manager;
            cachedOptions = options;
            cachedClasspathStamp = stamp;
            if (shouldUseCachedProcessors(parsed.options)) {
                ensureProcessorCache(compiler, parsed.pathValues);
            }
            // 用已缓存的文件管理器和注解处理器跑一次纯内存空编译（不读用户源码、不写磁盘），
            // 把 javac / Lombok 首次 AST 初始化成本前移到服务启动阶段。
            IsolatedWarmupFileManager isolated = new IsolatedWarmupFileManager(manager);
            DiagnosticCollector<JavaFileObject> diagnostics = new DiagnosticCollector<JavaFileObject>();
            List<String> warmupOpts = new ArrayList<String>();
            for (int i = 0; i < parsed.options.size(); i++) {
                String opt = parsed.options.get(i);
                if ("-d".equals(opt) || "-s".equals(opt)) {
                    i++;
                    continue;
                }
                warmupOpts.add(opt);
            }
            JavaCompiler.CompilationTask task = compiler.getTask(
                    null,
                    isolated,
                    diagnostics,
                    warmupOpts,
                    null,
                    Collections.singletonList(new WarmupSource()));
            List<javax.annotation.processing.Processor> processors = instantiateCachedProcessors();
            if (processors != null && !processors.isEmpty()) {
                task.setProcessors(processors);
            }
            task.call();
        } catch (Throwable failure) {
            System.err.println("[EchoCompiler] Argfile warmup skipped: " + failure);
            closeCachedManager();
        }
    }

    private static void printDiagnostics(DiagnosticCollector<JavaFileObject> diagnostics) {
        for (Diagnostic<? extends JavaFileObject> diagnostic : diagnostics.getDiagnostics()) {
            String kind = diagnostic.getKind() == Diagnostic.Kind.ERROR ? "error"
                    : diagnostic.getKind() == Diagnostic.Kind.WARNING ? "warning" : "note";
            JavaFileObject source = diagnostic.getSource();
            String message = diagnostic.getMessage(null);
            if (source != null) {
                System.err.println(source.getName() + ":" + diagnostic.getLineNumber() + ": " + kind + ": " + message);
            } else {
                System.err.println(kind + ": " + message);
            }
        }
    }

    private static synchronized CompileOutcome fallbackRun(JavaCompiler compiler, String argfile) {
        closeCachedManager();
        long started = System.nanoTime();
        try {
            // 读取已有 javac @argfile；诊断走 stderr，保持 stdout 行协议干净。
            int exit = compiler.run(null, System.err, System.err, "@" + argfile);
            return new CompileOutcome(exit, elapsedMs(started), false);
        } catch (Throwable failure) {
            System.err.println("[EchoCompiler] Compiler invocation failed: " + failure);
            return new CompileOutcome(-1, elapsedMs(started), false);
        }
    }

    private static synchronized CompileOutcome compile(JavaCompiler compiler, String argfile) {
        List<String> tokens;
        try {
            byte[] bytes = Files.readAllBytes(Paths.get(argfile));
            tokens = tokenizeArgfile(new String(bytes, Charset.defaultCharset()));
        } catch (Throwable failure) {
            return fallbackRun(compiler, argfile);
        }
        ParsedArgs parsed = parseArgs(tokens);
        if (parsed == null) {
            return fallbackRun(compiler, argfile);
        }
        try {
            String options = parsed.options.toString();
            String stamp = classpathStamp(parsed.pathValues);
            boolean reused = cachedManager != null && options.equals(cachedOptions)
                    && stamp.equals(cachedClasspathStamp);
            if (!reused) {
                // 参数或 classpath jar 变化时先关闭旧管理器，释放旧 jar 句柄并避免过期类路径。
                closeCachedManager();
                StandardJavaFileManager manager = compiler.getStandardFileManager(null, null, null);
                if (manager == null) {
                    return fallbackRun(compiler, argfile);
                }
                cachedManager = manager;
                cachedOptions = options;
                cachedClasspathStamp = stamp;
            }
            StandardJavaFileManager manager = cachedManager;
            try {
                // 清理内容缓存，确保修改后的源码与新增 class 被重新读取；保留同参数容器复用。
                manager.flush();
            } catch (Throwable ignored) {
                // 刷新不支持时仍尝试编译；若失败由外层回退 compiler.run。
            }
            Iterable<? extends JavaFileObject> units = manager.getJavaFileObjectsFromStrings(parsed.sources);
            DiagnosticCollector<JavaFileObject> diagnostics = new DiagnosticCollector<JavaFileObject>();
            JavaCompiler.CompilationTask task = compiler.getTask(null, manager, diagnostics, parsed.options, null, units);
            if (shouldUseCachedProcessors(parsed.options)) {
                ensureProcessorCache(compiler, parsed.pathValues);
                List<Processor> cachedProcessors = instantiateCachedProcessors();
                if (cachedProcessors != null) {
                    task.setProcessors(cachedProcessors);
                }
            }
            long started = System.nanoTime();
            boolean ok = Boolean.TRUE.equals(task.call());
            long javacMs = elapsedMs(started);
            printDiagnostics(diagnostics);
            return new CompileOutcome(ok ? 0 : 1, javacMs, reused);
        } catch (Throwable failure) {
            System.err.println("[EchoCompiler] Resident compile failed, falling back: " + failure);
            return fallbackRun(compiler, argfile);
        }
    }

    public static void main(String[] args) throws Exception {
        PrintStream protocol = new PrintStream(System.out, true, "UTF-8");
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        if (compiler == null) {
            protocol.println(UNAVAILABLE + " Java compiler unavailable (requires a JDK, not a JRE)");
            protocol.flush();
            System.exit(2);
        }
        boolean warmupRequested = false;
        String warmupArgfile = null;
        if (args != null) {
            for (int i = 0; i < args.length; i++) {
                String arg = args[i];
                if (WARMUP_FLAG.equals(arg)) {
                    warmupRequested = true;
                } else if (WARMUP_ARGFILE_FLAG.equals(arg) && i + 1 < args.length) {
                    warmupArgfile = args[++i];
                    warmupRequested = true;
                }
            }
        }
        if (warmupRequested) {
            warmup(compiler);
            if (warmupArgfile != null) {
                warmupFromArgfile(compiler, warmupArgfile);
            }
        }
        protocol.println(READY);
        protocol.flush();
        BufferedReader reader = new BufferedReader(new InputStreamReader(System.in, StandardCharsets.UTF_8));
        try {
            String line;
            while ((line = reader.readLine()) != null) {
                if (line.isEmpty()) continue;
                int tab = line.indexOf('\t');
                if (tab <= 0 || tab + 1 >= line.length()) {
                    System.err.println("[EchoCompiler] Ignored malformed request line");
                    continue;
                }
                long seq;
                try {
                    seq = Long.parseLong(line.substring(0, tab));
                } catch (NumberFormatException e) {
                    System.err.println("[EchoCompiler] Ignored request with invalid sequence");
                    continue;
                }
                if (seq <= 0) {
                    System.err.println("[EchoCompiler] Ignored request with non-positive sequence");
                    continue;
                }
                String argfile = line.substring(tab + 1);
                CompileOutcome result = compile(compiler, argfile);
                protocol.println(RESULT + " {\"seq\":" + seq + ",\"exit\":" + result.exit
                        + ",\"javac_ms\":" + result.javacMs + ",\"reused\":" + result.reused + "}");
                protocol.flush();
            }
        } finally {
            synchronized (EchoCompiler.class) {
                closeCachedManager();
            }
        }
    }
}
