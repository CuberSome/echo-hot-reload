package bench011.app;

import javax.sql.DataSource;
import java.nio.file.Path;
import java.nio.file.Paths;
import org.apache.ibatis.session.SqlSessionFactory;
import org.h2.jdbcx.JdbcDataSource;
import org.mybatis.spring.SqlSessionFactoryBean;
import org.mybatis.spring.annotation.MapperScan;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.context.annotation.Bean;
import org.springframework.context.annotation.Configuration;
import org.springframework.core.io.FileSystemResource;
import org.springframework.core.io.Resource;

@Configuration
@MapperScan("bench011.mapper")
public class BenchConfig {
    @Bean
    public DataSource dataSource() {
        JdbcDataSource ds = new JdbcDataSource();
        ds.setURL("jdbc:h2:mem:bench011;DB_CLOSE_DELAY=-1");
        ds.setUser("sa");
        ds.setPassword("");
        return ds;
    }

    @Bean
    public SqlSessionFactory sqlSessionFactory(
            DataSource dataSource,
            @Value("${bench.mapper.xml}") String mapperXml) throws Exception {
        SqlSessionFactoryBean bean = new SqlSessionFactoryBean();
        bean.setDataSource(dataSource);
        Path mapperPath = Paths.get(mapperXml).toAbsolutePath().normalize();
        // 标准 MyBatis-Spring FileSystemResource 路径，loadedResources 中资源串为 file [绝对路径]。
        bean.setMapperLocations(new Resource[]{new FileSystemResource(mapperPath.toFile())});
        Path mybatisConfig = mapperPath.resolveSibling("mybatis-config.xml");
        bean.setConfigLocation(new FileSystemResource(mybatisConfig.toFile()));
        return bean.getObject();
    }
}
