package echodebug;

import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.concurrent.atomic.AtomicInteger;
import org.springframework.boot.WebApplicationType;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.boot.builder.SpringApplicationBuilder;
import org.springframework.cloud.context.environment.EnvironmentChangeEvent;
import org.springframework.cloud.context.refresh.ContextRefresher;
import org.springframework.cloud.context.scope.refresh.RefreshScope;
import org.springframework.context.ApplicationListener;
import org.springframework.context.ConfigurableApplicationContext;
import org.springframework.context.support.LiveBeansView;

@SpringBootApplication
public class EchoDebugApp {
    private static final AtomicInteger REFRESH_EVENTS = new AtomicInteger();

    public static void main(String[] args) throws Exception {
        ConfigurableApplicationContext ctx = new SpringApplicationBuilder(EchoDebugApp.class)
            .web(WebApplicationType.NONE)
            .properties(
                "spring.liveBeansView.mbeanDomain=echo-debug",
                "spring.main.banner-mode=off")
            .run(args);
        java.lang.reflect.Method register = LiveBeansView.class.getDeclaredMethod(
            "registerApplicationContext", ConfigurableApplicationContext.class);
        register.setAccessible(true);
        register.invoke(null, ctx);
        ctx.addApplicationListener((ApplicationListener<EnvironmentChangeEvent>) event -> {
            int n = REFRESH_EVENTS.incrementAndGet();
            System.out.println("ENV_CHANGE_EVENT=" + n + " keys=" + event.getKeys());
            System.out.flush();
        });
        boolean hasRefresher = !ctx.getBeansOfType(ContextRefresher.class).isEmpty();
        boolean hasRefreshScope = !ctx.getBeansOfType(RefreshScope.class).isEmpty();
        System.out.println("SPRING_READY beans=" + ctx.getBeanDefinitionCount()
            + " refresher=" + hasRefresher + " refreshScope=" + hasRefreshScope);
        System.out.flush();
        Path stop = Paths.get(args.length > 0 ? args[0] : "stop.flag");
        long deadline = System.currentTimeMillis() + 120000L;
        int last = -1;
        while (System.currentTimeMillis() < deadline && !Files.exists(stop)) {
            int v = DebugTarget.value();
            if (v != last) {
                System.out.println("VALUE=" + v);
                System.out.flush();
                last = v;
            }
            Thread.sleep(120L);
        }
        ctx.close();
    }
}
