package bench011.jdi;

import com.sun.jdi.Bootstrap;
import com.sun.jdi.ReferenceType;
import com.sun.jdi.VirtualMachine;
import com.sun.jdi.connect.AttachingConnector;
import com.sun.jdi.connect.Connector;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.Collections;
import java.util.List;
import java.util.Map;

public final class JdiRedefiner {
    public static void main(String[] args) throws Exception {
        int port = Integer.parseInt(args[0]);
        Path commandFile = Paths.get(args[1]).toAbsolutePath().normalize();
        Path resultFile = Paths.get(args[2]).toAbsolutePath().normalize();
        Path readyFile = Paths.get(args[3]).toAbsolutePath().normalize();
        Path stopFile = Paths.get(args[4]).toAbsolutePath().normalize();

        AttachingConnector connector = null;
        for (Connector c : Bootstrap.virtualMachineManager().attachingConnectors()) {
            if ("com.sun.jdi.SocketAttach".equals(c.name())) {
                connector = (AttachingConnector) c;
            }
        }
        if (connector == null) throw new IllegalStateException("SocketAttach connector unavailable");
        Map<String, Connector.Argument> connectorArgs = connector.defaultArguments();
        ((Connector.StringArgument) connectorArgs.get("hostname")).setValue("127.0.0.1");
        ((Connector.IntegerArgument) connectorArgs.get("port")).setValue(port);
        VirtualMachine vm = connector.attach(connectorArgs);
        writeAtomic(readyFile, "READY\n");

        String lastCommand = "";
        while (!Files.exists(stopFile)) {
            if (!Files.isRegularFile(commandFile)) {
                Thread.sleep(2L);
                continue;
            }
            String command;
            try {
                command = new String(Files.readAllBytes(commandFile), StandardCharsets.UTF_8).trim();
            } catch (Exception e) {
                Thread.sleep(2L);
                continue;
            }
            if (command.isEmpty() || command.equals(lastCommand)) {
                Thread.sleep(2L);
                continue;
            }
            lastCommand = command;
            if (command.equals("STOP")) break;
            String[] parts = command.split("\\|", 3);
            if (parts.length != 3) {
                writeAtomic(resultFile, "status=ERROR|error=bad command format\n");
                continue;
            }
            String round = parts[0];
            String className = parts[1];
            Path classFile = Paths.get(parts[2]);
            try {
                byte[] replacement = Files.readAllBytes(classFile);
                List<ReferenceType> types = vm.classesByName(className);
                if (types.size() != 1) {
                    throw new IllegalStateException("expected one loaded class " + className + " but found " + types.size());
                }
                long t0 = System.nanoTime();
                vm.suspend();
                long t1 = System.nanoTime();
                vm.redefineClasses(Collections.singletonMap(types.get(0), replacement));
                long t2 = System.nanoTime();
                vm.resume();
                long t3 = System.nanoTime();
                String result = "round=" + round
                    + "|status=OK"
                    + "|bytes=" + replacement.length
                    + "|suspend_ns=" + (t1 - t0)
                    + "|redefine_ns=" + (t2 - t1)
                    + "|resume_ns=" + (t3 - t2)
                    + "|total_ns=" + (t3 - t0)
                    + "|finished_at_ms=" + System.currentTimeMillis()
                    + "\n";
                writeAtomic(resultFile, result);
            } catch (Throwable e) {
                writeAtomic(resultFile, "round=" + round + "|status=ERROR|error="
                    + flatten(String.valueOf(e)) + "\n");
            }
        }
        try {
            vm.dispose();
        } catch (Throwable ignored) {
        }
    }

    private static void writeAtomic(Path target, String text) throws Exception {
        Path tmp = target.resolveSibling(target.getFileName().toString() + ".tmp");
        Files.write(tmp, text.getBytes(StandardCharsets.UTF_8));
        try {
            Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE);
        } catch (Exception e) {
            Files.move(tmp, target, StandardCopyOption.REPLACE_EXISTING);
        }
    }

    private static String flatten(String text) {
        return text.replace('|', '/').replace('\r', ' ').replace('\n', ' ');
    }
}
