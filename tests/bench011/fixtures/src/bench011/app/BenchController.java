package bench011.app;

import bench011.mapper.BenchMapper;
import bench011.mapper.BenchUrlMapper;
import java.lang.management.ManagementFactory;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.Map;
import org.apache.ibatis.mapping.BoundSql;
import org.apache.ibatis.mapping.MappedStatement;
import org.apache.ibatis.session.Configuration;
import org.apache.ibatis.session.SqlSessionFactory;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.RestController;
import java.lang.reflect.Field;
import java.util.Set;

@RestController
public class BenchController {
    private final BenchMapper mapper;
    private final BenchUrlMapper urlMapper;
    private final SqlSessionFactory factory;
    private final String mapperXml;

    public BenchController(
            BenchMapper mapper,
            BenchUrlMapper urlMapper,
            SqlSessionFactory factory,
            @Value("${bench.mapper.xml}") String mapperXml) {
        this.mapper = mapper;
        this.urlMapper = urlMapper;
        this.factory = factory;
        this.mapperXml = Paths.get(mapperXml).toAbsolutePath().normalize().toString();
    }

    @GetMapping("/method")
    public Map<String, Object> method() {
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("pid", pid());
        out.put("methodValue", MethodTarget.value());
        return out;
    }

    @GetMapping("/xml")
    public Map<String, Object> xml() {
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("pid", pid());
        out.put("xmlValue", mapper.selectXmlValue());
        out.put("urlXmlValue", urlMapper.selectUrlValue());
        return out;
    }

    @GetMapping("/status")
    public Map<String, Object> status() throws Exception {
        Configuration config = factory.getConfiguration();
        MappedStatement statement = config.getMappedStatement("bench011.mapper.BenchMapper.selectXmlValue");
        BoundSql boundSql = statement.getBoundSql(null);
        MappedStatement urlStatement = config.getMappedStatement("bench011.mapper.BenchUrlMapper.selectUrlValue");
        BoundSql urlBoundSql = urlStatement.getBoundSql(null);
        Path xmlPath = Paths.get(mapperXml);
        Field loadedField = null;
        Class<?> current = config.getClass();
        while (current != null) {
            try {
                loadedField = current.getDeclaredField("loadedResources");
                break;
            } catch (NoSuchFieldException ignored) {
                current = current.getSuperclass();
            }
        }
        if (loadedField == null) throw new IllegalStateException("loadedResources field not found");
        loadedField.setAccessible(true);
        @SuppressWarnings("unchecked")
        Set<String> loaded = (Set<String>) loadedField.get(config);
        Map<String, Object> out = new LinkedHashMap<>();
        out.put("pid", pid());
        out.put("methodValue", MethodTarget.value());
        out.put("xmlValue", mapper.selectXmlValue());
        out.put("urlXmlValue", urlMapper.selectUrlValue());
        out.put("factoryIdentity", System.identityHashCode(factory));
        out.put("configurationIdentity", System.identityHashCode(config));
        out.put("mapperIdentity", System.identityHashCode(mapper));
        out.put("loadedResources", new ArrayList<>(loaded));
        out.put("sql", boundSql.getSql());
        out.put("urlSql", urlBoundSql.getSql());
        out.put("mapperXml", mapperXml);
        out.put("xmlMtimeMs", Files.getLastModifiedTime(xmlPath).toMillis());
        return out;
    }

    private static String pid() {
        return ManagementFactory.getRuntimeMXBean().getName().split("@")[0];
    }
}
