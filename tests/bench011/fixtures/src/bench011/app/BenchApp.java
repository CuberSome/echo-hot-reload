package bench011.app;

import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.lang.management.ManagementFactory;
import org.springframework.boot.WebApplicationType;
import org.springframework.boot.builder.SpringApplicationBuilder;
import org.springframework.boot.web.context.WebServerApplicationContext;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.context.ConfigurableApplicationContext;

@SpringBootApplication
public class BenchApp {
    public static void main(String[] args) throws Exception {
        Path mapperXml = Paths.get(args[0]).toAbsolutePath().normalize();
        Path stopFile = Paths.get(args[1]).toAbsolutePath().normalize();
        ConfigurableApplicationContext ctx = new SpringApplicationBuilder(BenchApp.class)
            .web(WebApplicationType.SERVLET)
            .properties(
                "server.address=127.0.0.1",
                "server.port=0",
                "spring.main.banner-mode=off",
                "spring.main.logStartupInfo=false",
                "logging.level.root=WARN",
                "bench.mapper.xml=" + mapperXml)
            .run();
        int port = ((WebServerApplicationContext) ctx).getWebServer().getPort();
        String pid = ManagementFactory.getRuntimeMXBean().getName().split("@")[0];
        System.out.println("APP_READY port=" + port + " pid=" + pid + " mapperXml=" + mapperXml);
        System.out.flush();
        while (!Files.exists(stopFile)) {
            Thread.sleep(100L);
        }
        ctx.close();
    }
}
