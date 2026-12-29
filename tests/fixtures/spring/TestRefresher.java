import java.util.Set;
import org.springframework.cloud.context.refresh.ContextRefresher;
import org.springframework.cloud.context.scope.refresh.RefreshScope;
import org.springframework.context.ConfigurableApplicationContext;

public class TestRefresher extends ContextRefresher {
    public static int calls = 0;
    public TestRefresher(ConfigurableApplicationContext context, RefreshScope scope) {
        super(context, scope);
        System.out.println("CTOR_CTX_NULL=" + (getContext() == null));
    }
    @Override
    protected void updateEnvironment() {
        calls++;
        System.out.println("REFRESH_CALL=" + calls);
    }
    @Override
    public synchronized Set<String> refresh() {
        System.out.println("REFRESH_BEGIN_CTX_NULL=" + (getContext() == null));
        try {
            return super.refresh();
        } catch (RuntimeException e) {
            e.printStackTrace(System.out);
            throw e;
        } finally {
            System.out.println("REFRESH_END_CTX_NULL=" + (getContext() == null));
        }
    }
}
