package dev.echo.agent;

import java.io.ByteArrayOutputStream;
import java.io.PrintStream;
import java.lang.instrument.Instrumentation;
import java.lang.reflect.Proxy;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * 无外部测试框架的可靠性集成测试：真实启动 EchoAgent refresh-only 线程，
 * 用桩 Instrumentation 模拟无 Spring 上下文，验证残留请求、错误目标、正常回执与锁冲突。
 */
public final class EchoAgentReliabilityTest {
    private static final Path BASE = Paths.get(System.getProperty("echo.test.dir", "target/echo-hot-reload-java-it"));

    public static void main(String[] args) throws Exception {
        testStartupIgnoresResidualOldRequestWrongTargetAndNormalReceipt();
        testLockConflictDoesNotOverwriteStatus();
        System.out.println("EchoAgentReliabilityTest: 2 scenarios passed");
    }

    private static void testStartupIgnoresResidualOldRequestWrongTargetAndNormalReceipt() throws Exception {
        Path dir = BASE.resolve("main-" + System.nanoTime());
        Files.createDirectories(dir);
        Path config = dir.resolve("agent.properties");
        Files.write(config, "mode=refresh-only\n".getBytes(StandardCharsets.UTF_8));
        // 残留旧请求：无 target，且 seq 较低；refresh-only 启动必须忽略而不是立刻刷新。
        writeRequest(dir, "{\"seq\":1,\"session\":\"old-host\",\"classes\":[\"com.a.Old\"],\"error\":null}");
        EchoAgent.premain(config.toAbsolutePath().toString(), stubInstrumentation());
        waitFor(dir, () -> {
            try { return readStatus(dir).contains("\"state\":\"ready\""); }
            catch (Exception e) { return false; }
        }, "agent ready");
        Thread.sleep(700);
        String ready = readStatus(dir);
        assertTrue(ready.contains("\"state\":\"ready\""), "stale request must not trigger refresh: " + ready);
        assertTrue(ready.contains("\"request_seq\":0"), "startup must clear stale receipt: " + ready);
        assertTrue(ready.contains("\"host_session\":\"\""), "startup stale request must not bind host session: " + ready);
        String session = field(ready, "session");
        assertTrue(session.matches("[0-9a-fA-F-]{36}"), "agent UUID expected: " + session);

        // 错误目标：严格拒绝且不刷新，回执记录请求的 target/seq 供插件识别非本 Agent 请求。
        writeRequest(dir, "{\"seq\":2,\"target\":\"wrong-agent-uuid\",\"session\":\"dbg\",\"classes\":[\"com.a.Foo\"],\"error\":null}");
        waitFor(dir, () -> {
            try { return readStatus(dir).contains("\"request_seq\":2"); }
            catch (Exception e) { return false; }
        }, "wrong target rejection");
        String rejected = readStatus(dir);
        assertTrue(rejected.contains("\"state\":\"refresh_failed\""), "wrong target must fail: " + rejected);
        assertTrue(rejected.contains("\"request_target\":\"wrong-agent-uuid\""), rejected);
        assertTrue(rejected.contains("\"host_session\":\"\""), "wrong target must not bind host session: " + rejected);
        assertTrue(rejected.contains("target Agent UUID does not match"), rejected);

        // 重放旧 seq：即使内容不同也不能覆盖已有回执。
        writeRequest(dir, "{\"seq\":2,\"target\":\"wrong-agent-uuid\",\"session\":\"dbg\",\"classes\":[\"com.a.Replay\"],\"error\":null}");
        Thread.sleep(600);
        assertEquals(rejected, readStatus(dir), "duplicate/old seq must not overwrite status");

        // 正常回执：目标 UUID + 唯一 seq 匹配，Agent 执行刷新检查并回报。
        writeRequest(dir, "{\"seq\":10,\"target\":\"" + session + "\",\"session\":\"dbg\",\"classes\":[\"com.a.Foo\"],\"error\":null}");
        waitFor(dir, () -> {
            try { return readStatus(dir).contains("\"request_seq\":10"); }
            catch (Exception e) { return false; }
        }, "normal matching receipt");
        String receipt = readStatus(dir);
        assertTrue(receipt.contains("\"state\":\"refresh_skipped\""), "no Spring context should skip: " + receipt);
        assertTrue(receipt.contains("\"request_target\":\"" + session + "\""), receipt);
        assertTrue(receipt.contains("\"request_seq\":10"), receipt);
        assertTrue(receipt.contains("\"host_session\":\"\""), "valid request must not persist host session binding: " + receipt);

        // 旧请求（seq 9）即使 target 正确，也不能覆盖 seq 10 的正常回执。
        writeRequest(dir, "{\"seq\":9,\"target\":\"" + session + "\",\"session\":\"dbg\",\"classes\":[\"com.a.Old\"],\"error\":null}");
        Thread.sleep(600);
        assertEquals(receipt, readStatus(dir), "older seq must not overwrite newer receipt");
    }

    private static void testLockConflictDoesNotOverwriteStatus() throws Exception {
        Path dir = BASE.resolve("conflict-" + System.nanoTime());
        Files.createDirectories(dir);
        Path config = dir.resolve("agent.properties");
        Files.write(config, "mode=refresh-only\n".getBytes(StandardCharsets.UTF_8));
        EchoAgent.premain(config.toAbsolutePath().toString(), stubInstrumentation());
        waitFor(dir, () -> {
            try { return readStatus(dir).contains("\"state\":\"ready\""); }
            catch (Exception e) { return false; }
        }, "first agent ready");
        String before = readStatus(dir);

        ByteArrayOutputStream errors = new ByteArrayOutputStream();
        PrintStream original = System.err;
        System.setErr(new PrintStream(errors, true, "UTF-8"));
        try {
            EchoAgent.premain(config.toAbsolutePath().toString(), stubInstrumentation());
        } finally {
            System.setErr(original);
        }
        String stderr = new String(errors.toByteArray(), StandardCharsets.UTF_8);
        assertTrue(stderr.contains("START_FAILED") && stderr.contains("LOCK_CONFLICT"), "conflict must be explicit: " + stderr);
        Thread.sleep(300);
        assertEquals(before, readStatus(dir), "second Agent must not overwrite normal status");
    }

    private static Instrumentation stubInstrumentation() {
        return (Instrumentation) Proxy.newProxyInstance(
            EchoAgentReliabilityTest.class.getClassLoader(),
            new Class<?>[]{Instrumentation.class},
            (proxy, method, args) -> {
                switch (method.getName()) {
                    case "isRedefineClassesSupported": return true;
                    case "getAllLoadedClasses": return new Class<?>[0];
                    case "getInitiatedClasses": return new Class<?>[0];
                    case "getObjectSize": return 0L;
                    case "isModifiableClass": return false;
                    case "toString": return "StubInstrumentation";
                    case "hashCode": return System.identityHashCode(proxy);
                    case "equals": return proxy == args[0];
                    default: return null;
                }
            });
    }

    private static void writeRequest(Path dir, String json) throws Exception {
        Path target = dir.resolve("refresh-request.json");
        Path tmp = dir.resolve("refresh-request.json.tmp");
        Files.write(tmp, json.getBytes(StandardCharsets.UTF_8));
        try { Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE); }
        catch (AtomicMoveNotSupportedException e) { Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING); }
    }

    private static String readStatus(Path dir) throws Exception {
        return new String(Files.readAllBytes(dir.resolve("status.json")), StandardCharsets.UTF_8);
    }

    private static String field(String json, String key) {
        Matcher m = Pattern.compile("\"" + Pattern.quote(key) + "\"\\s*:\\s*\"([^\"]*)\"").matcher(json);
        return m.find() ? m.group(1) : "";
    }

    private static void waitFor(Path dir, Check check, String what) throws Exception {
        long deadline = System.currentTimeMillis() + 5000;
        while (System.currentTimeMillis() < deadline) {
            if (check.ok()) return;
            Thread.sleep(50);
        }
        throw new AssertionError("Timed out waiting for " + what + " in " + dir);
    }

    private interface Check { boolean ok() throws Exception; }

    private static void assertTrue(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    private static void assertEquals(String expected, String actual, String message) {
        if (!expected.equals(actual)) throw new AssertionError(message + "\nexpected: " + expected + "\nactual: " + actual);
    }
}
