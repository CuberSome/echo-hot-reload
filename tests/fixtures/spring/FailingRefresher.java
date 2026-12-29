import java.util.Set;
import org.springframework.cloud.context.refresh.ContextRefresher;
import org.springframework.cloud.context.scope.refresh.RefreshScope;
import org.springframework.context.ConfigurableApplicationContext;

public class FailingRefresher extends ContextRefresher {
    public static int calls = 0;
    public FailingRefresher(ConfigurableApplicationContext context, RefreshScope scope) {
        super(context, scope);
    }
    @Override
    protected void updateEnvironment() {
        System.out.println("UPDATE_ENV");
    }
    @Override
    public synchronized Set<String> refresh() {
        calls++;
        System.out.println("FAIL_REFRESH_CALL=" + calls);
        throw new IllegalStateException("boom-refresh");
    }
}
