package benchjar;

import java.io.ByteArrayInputStream;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Enumeration;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;

import org.apache.ibatis.builder.xml.XMLMapperBuilder;
import org.apache.ibatis.session.Configuration;
import org.apache.ibatis.session.SqlSessionFactory;
import org.apache.ibatis.session.defaults.DefaultSqlSessionFactory;
import org.springframework.context.support.LiveBeansView;

/**
 * 临时真实 jar 资源夹具：17 份 mapper XML 打包进临时 jar 后由真实 MyBatis 解析加载，
 * 再通过 Echo Agent refresh-only 请求反复刷新，观察同 PID、SQL 保留与 skipped 计数。
 */
public final class RefreshOnlyJarApp {
    public static final class FakeContext {
        private final SqlSessionFactory factory;
        FakeContext(SqlSessionFactory factory) { this.factory = factory; }
        public Map<String, Object> getBeansOfType(Class<?> type) {
            Map<String, Object> beans = new HashMap<String, Object>();
            if (type != null && type.isInstance(factory)) beans.put("sqlSessionFactory", factory);
            return beans;
        }
    }

    public static void main(String[] args) throws Exception {
        Path jarPath = Paths.get(args[0]).toAbsolutePath().normalize();
        Path localXml = Paths.get(args[1]).toAbsolutePath().normalize();
        Path stateFile = Paths.get(args[2]).toAbsolutePath().normalize();
        Path stopFile = Paths.get(args[3]).toAbsolutePath().normalize();
        List<String> ids = new ArrayList<String>();
        Configuration configuration = new Configuration();
        String jarSlash = jarPath.toString().replace('\\', '/').replaceFirst("^/+", "");
        try (JarFile jar = new JarFile(jarPath.toFile())) {
            List<String> names = new ArrayList<String>();
            Enumeration<JarEntry> entries = jar.entries();
            while (entries.hasMoreElements()) {
                JarEntry entry = entries.nextElement();
                if (!entry.isDirectory() && entry.getName().endsWith(".xml")) names.add(entry.getName());
            }
            Collections.sort(names);
            for (String name : names) {
                byte[] bytes;
                try (InputStream in = jar.getInputStream(jar.getEntry(name))) {
                    bytes = in.readAllBytes();
                }
                String resource = "URL [jar:file:/" + jarSlash + "!/" + name + "]";
                new XMLMapperBuilder(new ByteArrayInputStream(bytes), configuration, resource,
                    configuration.getSqlFragments()).parse();
            }
        }
        String localResource = "file [" + localXml + "]";
        byte[] localBytes = Files.readAllBytes(localXml);
        new XMLMapperBuilder(new ByteArrayInputStream(localBytes), configuration, localResource,
            configuration.getSqlFragments()).parse();
        for (Object name : configuration.getMappedStatementNames()) {
            String id = String.valueOf(name);
            if (id.contains(".") && !ids.contains(id)) ids.add(id);
        }
        Collections.sort(ids);
        SqlSessionFactory factory = new DefaultSqlSessionFactory(configuration);
        LiveBeansView.register(new FakeContext(factory));
        String pid = java.lang.management.ManagementFactory.getRuntimeMXBean().getName().split("@")[0];
        System.out.println("APP_READY pid=" + pid);
        System.out.flush();
        while (!Files.exists(stopFile)) {
            StringBuilder text = new StringBuilder();
            text.append("pid=").append(pid).append('\n');
            for (String id : ids) {
                String sql = configuration.getMappedStatement(id).getBoundSql(null).getSql().replace('\r', ' ').replace('\n', ' ');
                text.append(id).append('=').append(sql).append('\n');
            }
            Path tmp = stateFile.resolveSibling(stateFile.getFileName().toString() + ".tmp");
            Files.write(tmp, text.toString().getBytes(StandardCharsets.UTF_8));
            try { Files.move(tmp, stateFile, StandardCopyOption.REPLACE_EXISTING, StandardCopyOption.ATOMIC_MOVE); }
            catch (java.nio.file.AtomicMoveNotSupportedException e) { Files.move(tmp, stateFile, StandardCopyOption.REPLACE_EXISTING); }
            Thread.sleep(50L);
        }
    }
}
