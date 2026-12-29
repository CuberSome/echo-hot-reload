import java.lang.reflect.Method;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import org.springframework.cloud.context.scope.refresh.RefreshScope;
import org.springframework.context.annotation.AnnotationConfigApplicationContext;
import org.springframework.context.support.LiveBeansView;

public class FailingDemo {
    public static void main(String[] args) throws Exception {
        System.setProperty("spring.liveBeansView.mbeanDomain", "probe");
        AnnotationConfigApplicationContext ctx = new AnnotationConfigApplicationContext();
        ctx.registerBean("refreshScope", RefreshScope.class);
        ctx.refresh();
        RefreshScope scope = ctx.getBean(RefreshScope.class);
        ctx.getBeanFactory().registerSingleton("failingRefresher", new FailingRefresher(ctx, scope));
        Method register = LiveBeansView.class.getDeclaredMethod("registerApplicationContext",
                org.springframework.context.ConfigurableApplicationContext.class);
        register.setAccessible(true);
        register.invoke(null, ctx);
        System.out.println("READY");
        Path stop = Paths.get(args.length > 0 ? args[0] : "stop.flag");
        long deadline = System.currentTimeMillis() + 30000;
        while (System.currentTimeMillis() < deadline && !Files.exists(stop)) {
            Thread.sleep(100);
        }
        ctx.close();
    }
}
