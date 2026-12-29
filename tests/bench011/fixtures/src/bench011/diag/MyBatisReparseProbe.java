package bench011.diag;

import java.io.InputStream;
import java.lang.reflect.Field;
import java.net.URL;
import java.util.Set;
import org.apache.ibatis.builder.xml.XMLMapperBuilder;
import org.apache.ibatis.session.Configuration;

/** 独立诊断：仅用于获取 MyBatis 同 Configuration 二次解析同一 mapper resource 的原始异常。 */
public final class MyBatisReparseProbe {
    public static void main(String[] args) throws Exception {
        String resource = args[0];
        Configuration configuration = new Configuration();
        parse(configuration, resource);
        System.out.println("FIRST_PARSE=OK");
        Field loadedField = Configuration.class.getDeclaredField("loadedResources");
        loadedField.setAccessible(true);
        @SuppressWarnings("unchecked")
        Set<String> loaded = (Set<String>) loadedField.get(configuration);
        loaded.remove(resource);
        try {
            parse(configuration, resource);
            System.out.println("SECOND_PARSE=OK");
        } catch (Throwable e) {
            Throwable root = e;
            while (root.getCause() != null && root.getCause() != root) root = root.getCause();
            System.out.println("SECOND_PARSE_ERROR=" + root.getClass().getName() + ": " + root.getMessage());
            e.printStackTrace(System.out);
            System.exit(3);
        }
    }

    private static void parse(Configuration configuration, String resource) throws Exception {
        try (InputStream in = new URL(resource).openStream()) {
            new XMLMapperBuilder(in, configuration, resource, configuration.getSqlFragments()).parse();
        }
    }
}
