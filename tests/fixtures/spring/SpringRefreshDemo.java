import java.lang.reflect.Method;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import org.springframework.cloud.context.scope.refresh.RefreshScope;
import org.springframework.context.annotation.AnnotationConfigApplicationContext;
import org.springframework.context.support.LiveBeansView;

public class SpringRefreshDemo {
    public static void main(String[] args) throws Exception {
        System.setProperty("spring.liveBeansView.mbeanDomain", "acceptance");
        AnnotationConfigApplicationContext ctx = new AnnotationConfigApplicationContext();
        ctx.registerBean("refreshScope", RefreshScope.class);
        ctx.refresh();
        RefreshScope scope = ctx.getBean(RefreshScope.class);
        TestRefresher refresher = new TestRefresher(ctx, scope);
        ctx.getBeanFactory().registerSingleton("testRefresher", refresher);
        Method register = LiveBeansView.class.getDeclaredMethod("registerApplicationContext",
                org.springframework.context.ConfigurableApplicationContext.class);
        register.setAccessible(true);
        register.invoke(null, ctx);
        System.out.println("SPRING_READY ContextBeans=" + ctx.getBeanDefinitionCount());
        Path stop = Paths.get(args.length > 0 ? args[0] : "stop.flag");
        long deadline = System.currentTimeMillis() + 60000;
        while (System.currentTimeMillis() < deadline && !Files.exists(stop)) {
            Thread.sleep(200);
        }
        System.out.println("REFRESH_TOTAL=" + TestRefresher.calls);
        ctx.close();
    }
}
