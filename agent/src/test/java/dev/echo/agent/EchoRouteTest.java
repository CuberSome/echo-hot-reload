package dev.echo.agent;

import java.lang.reflect.Method;

/**
 * 路由刷新方法解析回归测试：Spring 5.3 的 AbstractHandlerMethodMapping<T> 泛型擦除后
 * unregisterMapping/registerMapping 的参数是 Object，必须优先精确签名、再回退擦除签名。
 */
public final class EchoRouteTest {
    public static void main(String[] args) throws Exception {
        testPrefersExactSignature();
        testFallsBackToErasedObjectSignature();
        testMissingMethodReturnsNull();
        System.out.println("EchoRouteTest: exact preference, erased fallback and missing method passed");
    }

    public static final class RequestMappingInfo {}

    public static final class ExactMapping {
        public void unregisterMapping(RequestMappingInfo mapping) {}
        public void unregisterMapping(Object mapping) {}
        public void registerMapping(RequestMappingInfo mapping, Object handler, Method method) {}
        public void registerMapping(Object mapping, Object handler, Method method) {}
    }

    public static class GenericMappingBase<T> {
        public void unregisterMapping(T mapping) {}
        public void registerMapping(T mapping, Object handler, Method method) {}
    }

    public static final class ErasedMapping extends GenericMappingBase<RequestMappingInfo> {}

    private static void testPrefersExactSignature() {
        Method unregister = SpringRefresher.FrameworkCacheRefresher.findMappingMethod(
            ExactMapping.class, "unregisterMapping", RequestMappingInfo.class);
        assertTrue(unregister != null, "unregisterMapping must resolve");
        assertEquals(RequestMappingInfo.class.getName(),
            unregister.getParameterTypes()[0].getName(), "exact unregister signature must win");

        Method register = SpringRefresher.FrameworkCacheRefresher.findMappingMethod(
            ExactMapping.class, "registerMapping", RequestMappingInfo.class, Object.class, Method.class);
        assertTrue(register != null, "registerMapping must resolve");
        assertEquals(RequestMappingInfo.class.getName(),
            register.getParameterTypes()[0].getName(), "exact register signature must win");
    }

    private static void testFallsBackToErasedObjectSignature() {
        Method unregister = SpringRefresher.FrameworkCacheRefresher.findMappingMethod(
            ErasedMapping.class, "unregisterMapping", RequestMappingInfo.class);
        assertTrue(unregister != null, "erased unregisterMapping(Object) must resolve");
        assertTrue(unregister.getParameterTypes().length == 1
            && unregister.getParameterTypes()[0] == Object.class,
            "erased unregister must be Object, got " + describe(unregister));

        Method register = SpringRefresher.FrameworkCacheRefresher.findMappingMethod(
            ErasedMapping.class, "registerMapping", RequestMappingInfo.class, Object.class, Method.class);
        assertTrue(register != null, "erased registerMapping(Object,Object,Method) must resolve");
        Class<?>[] params = register == null ? new Class<?>[0] : register.getParameterTypes();
        assertTrue(params.length == 3
            && params[0] == Object.class && params[1] == Object.class && params[2] == Method.class,
            "erased register must be (Object,Object,Method), got " + describe(register));
    }

    private static void testMissingMethodReturnsNull() {
        assertTrue(SpringRefresher.FrameworkCacheRefresher.findMappingMethod(
            Object.class, "unregisterMapping", RequestMappingInfo.class) == null,
            "missing unregisterMapping must return null");
        assertTrue(SpringRefresher.FrameworkCacheRefresher.findMappingMethod(
            Object.class, "registerMapping", RequestMappingInfo.class, Object.class, Method.class) == null,
            "missing registerMapping must return null");
    }

    private static String describe(Method method) {
        return method == null ? "null" : method.toString();
    }

    private static void assertTrue(boolean condition, String message) {
        if (!condition) throw new AssertionError(message);
    }

    private static void assertEquals(String expected, String actual, String message) {
        if (!expected.equals(actual)) {
            throw new AssertionError(message + "\nexpected: " + expected + "\nactual: " + actual);
        }
    }
}
