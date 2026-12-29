package echodebug;

import com.sun.jdi.Bootstrap;
import com.sun.jdi.IntegerValue;
import com.sun.jdi.LocalVariable;
import com.sun.jdi.Location;
import com.sun.jdi.ReferenceType;
import com.sun.jdi.StackFrame;
import com.sun.jdi.ThreadReference;
import com.sun.jdi.Value;
import com.sun.jdi.VirtualMachine;
import com.sun.jdi.connect.AttachingConnector;
import com.sun.jdi.connect.Connector;
import com.sun.jdi.event.BreakpointEvent;
import com.sun.jdi.event.ClassPrepareEvent;
import com.sun.jdi.event.Event;
import com.sun.jdi.event.EventQueue;
import com.sun.jdi.event.EventSet;
import com.sun.jdi.request.BreakpointRequest;
import com.sun.jdi.request.ClassPrepareRequest;
import com.sun.jdi.request.EventRequest;
import com.sun.jdi.request.EventRequestManager;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.Collections;
import java.util.List;
import java.util.Map;

public final class JdiDriver {
    public static void main(String[] args) throws Exception {
        int port = Integer.parseInt(args[0]);
        Path v2Class = Paths.get(args[1]);
        Path appOut = Paths.get(args[2]);
        int breakLine = Integer.parseInt(args[3]);
        Path flowDir = Paths.get(args[4]);
        String className = "echodebug.DebugTarget";

        AttachingConnector connector = null;
        for (Connector c : Bootstrap.virtualMachineManager().attachingConnectors()) {
            if ("com.sun.jdi.SocketAttach".equals(c.name())) {
                connector = (AttachingConnector) c;
            }
        }
        if (connector == null) throw new IllegalStateException("SocketAttach connector unavailable");
        Map<String, Connector.Argument> arguments = connector.defaultArguments();
        ((Connector.StringArgument) arguments.get("hostname")).setValue("127.0.0.1");
        ((Connector.IntegerArgument) arguments.get("port")).setValue(port);
        VirtualMachine vm = connector.attach(arguments);
        System.out.println("JDWP_ATTACHED=true");
        System.out.flush();

        EventRequestManager erm = vm.eventRequestManager();
        ClassPrepareRequest prepare = erm.createClassPrepareRequest();
        prepare.addClassFilter(className);
        prepare.setSuspendPolicy(EventRequest.SUSPEND_ALL);
        prepare.enable();
        EventQueue queue = vm.eventQueue();
        vm.resume();
        ClassPrepareEvent prepareEvent = (ClassPrepareEvent) waitFor(queue, ClassPrepareEvent.class, 20000L);
        ReferenceType target = prepareEvent.referenceType();
        prepare.disable();
        Location location = findValueLocation(target, breakLine);
        BreakpointRequest firstBreakpoint = erm.createBreakpointRequest(location);
        firstBreakpoint.setSuspendPolicy(EventRequest.SUSPEND_ALL);
        firstBreakpoint.enable();
        System.out.println("BREAKPOINT_SET line=" + breakLine + " method=" + location.method().name());
        System.out.flush();
        vm.resume();

        BreakpointEvent hit1 = waitBreakpoint(queue, firstBreakpoint, 20000L);
        int value1 = readInt(hit1.thread().frame(0), "v");
        System.out.println("HIT1 value=" + value1 + " line=" + hit1.location().lineNumber());
        System.out.flush();
        if (value1 != 1) throw new IllegalStateException("expected first value 1 but got " + value1);

        byte[] replacement = Files.readAllBytes(v2Class);
        vm.redefineClasses(Collections.singletonMap(target, replacement));
        System.out.println("REDEFINE_OK class=" + target.name() + " bytes=" + replacement.length);
        System.out.flush();
        vm.resume();

        BreakpointEvent oldAfter = waitBreakpoint(queue, firstBreakpoint, 1800L);
        boolean oldHit = oldAfter != null;
        int oldValue = oldHit ? readInt(oldAfter.thread().frame(0), "v") : -1;
        System.out.println("OLD_BREAKPOINT_HIT_AFTER_REDEFINE=" + oldHit + (oldHit ? (" value=" + oldValue) : ""));
        System.out.flush();
        if (oldHit) {
            vm.resume();
        }
        boolean appPrintedNew = waitFileContains(appOut, "VALUE=2", 5000L);
        System.out.println("APP_VALUE_AFTER_REDEFINE=" + appPrintedNew);
        System.out.flush();

        try {
            firstBreakpoint.disable();
            erm.deleteEventRequest(firstBreakpoint);
        } catch (Exception ignored) {
        }
        Location refreshedLocation = findValueLocation(target, breakLine);
        BreakpointRequest resetBreakpoint = erm.createBreakpointRequest(refreshedLocation);
        resetBreakpoint.setSuspendPolicy(EventRequest.SUSPEND_ALL);
        resetBreakpoint.enable();
        BreakpointEvent hit2 = waitBreakpoint(queue, resetBreakpoint, 8000L);
        int value2 = readInt(hit2.thread().frame(0), "v");
        System.out.println("RESET_BREAKPOINT_HIT=true value=" + value2 + " line=" + hit2.location().lineNumber());
        System.out.flush();
        if (value2 != 2) throw new IllegalStateException("expected redefined value 2 but got " + value2);
        resetBreakpoint.disable();
        vm.resume();

        System.out.println("JDI_REGRESSION_PASS");
        System.out.flush();
        Path ready = flowDir.resolve("jdi-ready.flag");
        Path release = flowDir.resolve("jdi-release.flag");
        Files.write(ready, "ready\n".getBytes(StandardCharsets.UTF_8));
        long deadline = System.currentTimeMillis() + 30000L;
        while (System.currentTimeMillis() < deadline && !Files.exists(release)) {
            Thread.sleep(50L);
        }
    }

    private static Location findValueLocation(ReferenceType type, int line) throws Exception {
        List<Location> locations = type.locationsOfLine(line);
        for (Location location : locations) {
            if ("value".equals(location.method().name())) return location;
        }
        throw new IllegalStateException("no location for method value at line " + line + " in " + type.name());
    }

    private static int readInt(StackFrame frame, String name) throws Exception {
        LocalVariable variable = frame.visibleVariableByName(name);
        if (variable == null) throw new IllegalStateException("local variable not visible: " + name);
        Value value = frame.getValue(variable);
        if (!(value instanceof IntegerValue)) throw new IllegalStateException("local is not int: " + value);
        return ((IntegerValue) value).value();
    }

    private static Event waitFor(EventQueue queue, Class<? extends Event> wanted, long timeoutMs) throws Exception {
        long deadline = System.currentTimeMillis() + timeoutMs;
        while (System.currentTimeMillis() < deadline) {
            int remaining = (int) Math.max(1L, deadline - System.currentTimeMillis());
            EventSet set = queue.remove(remaining);
            if (set == null) continue;
            Event found = null;
            for (Event event : set) {
                if (wanted.isInstance(event)) {
                    found = event;
                    break;
                }
            }
            if (found != null) return found;
            set.resume();
        }
        throw new IllegalStateException("timed out waiting for " + wanted.getSimpleName());
    }

    private static BreakpointEvent waitBreakpoint(EventQueue queue, BreakpointRequest request, long timeoutMs) throws Exception {
        long deadline = System.currentTimeMillis() + timeoutMs;
        while (System.currentTimeMillis() < deadline) {
            int remaining = (int) Math.max(1L, deadline - System.currentTimeMillis());
            EventSet set = queue.remove(remaining);
            if (set == null) continue;
            for (Event event : set) {
                if (event instanceof BreakpointEvent) {
                    BreakpointEvent breakpointEvent = (BreakpointEvent) event;
                    if (breakpointEvent.request() == request) return breakpointEvent;
                }
            }
            set.resume();
        }
        return null;
    }

    private static boolean waitFileContains(Path file, String needle, long timeoutMs) throws Exception {
        long deadline = System.currentTimeMillis() + timeoutMs;
        while (System.currentTimeMillis() < deadline) {
            if (Files.isRegularFile(file)) {
                String text = new String(Files.readAllBytes(file), StandardCharsets.UTF_8);
                if (text.contains(needle)) return true;
            }
            Thread.sleep(50L);
        }
        return false;
    }
}
