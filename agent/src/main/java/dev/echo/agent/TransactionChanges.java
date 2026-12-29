package dev.echo.agent;

import java.lang.annotation.Annotation;
import java.lang.reflect.AnnotatedElement;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.lang.reflect.Proxy;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Deque;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;

/**
 * Refreshes Spring standard proxy transaction caches after a class has been
 * successfully redefined. Pure JDK reflection; no Spring JAR dependency.
 * Only existing singleton beans whose target matches the redefined class are
 * touched.
 */
final class TransactionChanges {
    private static final String TRANSACTIONAL = "org.springframework.transaction.annotation.Transactional";
    private static final String ADVISED = "org.springframework.aop.framework.Advised";
    private static final String ADVISED_SUPPORT = "org.springframework.aop.framework.AdvisedSupport";
    private static final String TRANSACTION_ATTRIBUTE_SOURCE =
            "org.springframework.transaction.interceptor.TransactionAttributeSource";
    private static final String ABSTRACT_TRANSACTION_ATTRIBUTE_SOURCE =
            "org.springframework.transaction.interceptor.AbstractFallbackTransactionAttributeSource";
    private static final String TRANSACTION_INTERCEPTOR =
            "org.springframework.transaction.interceptor.TransactionInterceptor";
    private static final String TRANSACTION_ASPECT_SUPPORT =
            "org.springframework.transaction.interceptor.TransactionAspectSupport";
    private static final String BEAN_FACTORY_TX_ADVISOR =
            "org.springframework.transaction.interceptor.BeanFactoryTransactionAttributeSourceAdvisor";
    private static final String TX_ADVISOR =
            "org.springframework.transaction.interceptor.TransactionAttributeSourceAdvisor";
    private static final String INTERNAL_TX_ADVISOR_BEAN =
            "org.springframework.transaction.config.internalTransactionAdvisor";
    private static final String ANNOTATION_SCANNER =
            "org.springframework.core.annotation.AnnotationsScanner";
    private static final String RESTART_TEXT =
            "\u9700\u8981\u624b\u52a8\u91cd\u542f";

    private TransactionChanges() {
    }

    /**
     * Returns "" when unrelated, "OK:..." on success, "ERR:..." on failure or
     * when a manual restart is required.
     */
    static String refresh(Class<?> type, java.util.List<Object> contexts) {
        if (type == null || contexts == null || contexts.isEmpty() || type == Object.class) return "";
        try {
            List<Object> beanFactories = collectBeanFactories(contexts);
            if (beanFactories.isEmpty()) return "";

            boolean needsTransaction = hasTransactionalAnnotation(type);
            IdentityHashMap<Object, Boolean> processedBeans = new IdentityHashMap<Object, Boolean>();
            IdentityHashMap<Object, Boolean> clearedSources = new IdentityHashMap<Object, Boolean>();
            List<String> errors = new ArrayList<String>();
            List<String> unproxiedBeans = new ArrayList<String>();
            int refreshedBeans = 0;
            int addedAdvisors = 0;
            int clearedAttributes = 0;
            boolean frameworkCachesCleared = false;

            for (Object beanFactory : beanFactories) {
                Map<?, ?> singletons = readSingletonObjects(beanFactory);
                if (singletons == null) continue;
                List<Object> targetBeanNames = new ArrayList<Object>();
                try {
                    String[] queriedNames = findTargetBeanNames(beanFactory, type);
                    if (queriedNames != null) {
                        for (String beanName : queriedNames) {
                            if (beanName == null || !singletons.containsKey(beanName)) continue;
                            if (singletons.get(beanName) == null) continue;
                            targetBeanNames.add(beanName);
                        }
                    } else {
                        targetBeanNames.addAll(new ArrayList<Object>(singletons.keySet()));
                    }
                } catch (Throwable e) {
                    errors.add("read singletons failed: " + rootMessage(e));
                    continue;
                }

                for (Object rawBeanName : targetBeanNames) {
                    Object bean = singletons.get(rawBeanName);
                    if (bean == null || processedBeans.containsKey(bean)) continue;

                    boolean advisedBean = implementsNamed(bean.getClass(), ADVISED);
                    Object advisedSupport = null;
                    Class<?> targetClass;
                    if (advisedBean) {
                        advisedSupport = findAdvisedSupport(bean);
                        targetClass = advisedSupport != null ? targetClassOf(advisedSupport) : null;
                        if (targetClass == null) targetClass = targetClassViaProxy(bean);
                    } else {
                        targetClass = bean.getClass();
                    }
                    if (!matchesTarget(type, targetClass, bean, advisedBean)) continue;
                    processedBeans.put(bean, Boolean.TRUE);

                    if (!advisedBean) {
                        if (needsTransaction) {
                            unproxiedBeans.add(beanName(rawBeanName) + "(" + bean.getClass().getName() + ")");
                        }
                        continue;
                    }
                    if (advisedSupport == null) {
                        if (needsTransaction) {
                            unproxiedBeans.add(beanName(rawBeanName) + "(" + bean.getClass().getName() + ")");
                        } else if (proxyHasTransactionAdvisor(bean)) {
                            errors.add("cannot read proxy configuration: " + beanName(rawBeanName));
                        }
                        continue;
                    }

                    List<Object> advisors = getAdvisors(advisedSupport);
                    boolean hasTransactionAdvisor = anyTransactionAdvisor(advisors);
                    if (!hasTransactionAdvisor && !needsTransaction) continue;

                    if (!frameworkCachesCleared) {
                        try {
                            clearTargetFrameworkCaches(type, bean.getClass().getClassLoader(), contexts);
                        } catch (Throwable e) {
                            errors.add("refresh Spring framework caches failed: " + rootMessage(e));
                        }
                        frameworkCachesCleared = true;
                    }

                    if (!hasTransactionAdvisor) {
                        Object transactionAdvisor = findTransactionAdvisor(singletons, beanFactory);
                        if (transactionAdvisor == null) {
                            errors.add("no transaction Advisor available for " + type.getName()
                                    + "; cannot add transaction support to existing proxy");
                            continue;
                        }
                        if (!advisorPresent(advisors, transactionAdvisor)) {
                            try {
                                addAdvisor(advisedSupport, transactionAdvisor);
                                addedAdvisors++;
                            } catch (Throwable e) {
                                String name = beanName(rawBeanName);
                                String msg = rootMessage(e);
                                if (msg.toLowerCase(java.util.Locale.ROOT).contains("frozen")) {
                                    errors.add("proxy " + name + " is frozen; cannot add transaction Advisor; "
                                            + RESTART_TEXT + " (manual restart required)");
                                } else {
                                    errors.add("add transaction Advisor to proxy " + name + " failed: " + msg);
                                }
                                continue;
                            }
                        }
                        advisors = getAdvisors(advisedSupport);
                        hasTransactionAdvisor = anyTransactionAdvisor(advisors);
                        if (!hasTransactionAdvisor) {
                            errors.add("transaction Advisor not active after adding to proxy "
                                    + beanName(rawBeanName));
                            continue;
                        }
                    }

                    List<Object> sources = new ArrayList<Object>();
                    IdentityHashMap<Object, Boolean> localSources = new IdentityHashMap<Object, Boolean>();
                    for (Object advisor : advisors) collectTransactionSources(advisor, sources, localSources);
                    if (sources.isEmpty()) {
                        errors.add("cannot locate transaction AttributeSource for " + type.getName());
                        continue;
                    }
                    int clearedThisBean = 0;
                    for (Object source : sources) {
                        if (clearedSources.containsKey(source)) continue;
                        clearedSources.put(source, Boolean.TRUE);
                        try {
                            clearedThisBean += clearAttributeCacheForTarget(source, type);
                            prefillAttributeCache(source, type);
                        } catch (Throwable e) {
                            errors.add("refresh transaction AttributeSource cache failed: " + rootMessage(e));
                        }
                    }
                    clearedAttributes += clearedThisBean;
                    try {
                        clearMethodChainCache(advisedSupport);
                    } catch (Throwable e) {
                        errors.add("refresh proxy method chain cache failed: " + rootMessage(e));
                    }
                    refreshedBeans++;
                }
            }

            if (!unproxiedBeans.isEmpty()) {
                String msg = "首次添加 @Transactional（原 Bean 无 AOP 代理）：" + join(unproxiedBeans, ", ")
                        + "；需重启服务生成事务代理（未自动重启），" + RESTART_TEXT;
                return "ERR:" + msg + appendErrors(errors);
            }
            if (!errors.isEmpty()) return "ERR:" + join(errors, "; ");
            if (refreshedBeans == 0) return "";
            return "OK:refreshed " + refreshedBeans + " target transaction proxy bean(s) (attribute cache entries cleared "
                    + clearedAttributes + (addedAdvisors > 0 ? ", Advisor added " + addedAdvisors : "") + ")";
        } catch (Throwable e) {
            return "ERR:transaction cache refresh failed: " + rootMessage(e);
        }
    }

    private static String appendErrors(List<String> errors) {
        if (errors == null || errors.isEmpty()) return "";
        return "; " + join(errors, "; ");
    }

    private static String join(List<String> values, String separator) {
        StringBuilder out = new StringBuilder();
        for (int i = 0; i < values.size(); i++) {
            if (i > 0) out.append(separator);
            out.append(values.get(i));
        }
        return out.toString();
    }

    private static String beanName(Object name) {
        return name == null ? "?" : String.valueOf(name);
    }

    private static List<Object> collectBeanFactories(List<Object> contexts) {
        List<Object> factories = new ArrayList<Object>();
        IdentityHashMap<Object, Boolean> seenContexts = new IdentityHashMap<Object, Boolean>();
        IdentityHashMap<Object, Boolean> seenFactories = new IdentityHashMap<Object, Boolean>();
        Deque<Object> queue = new ArrayDeque<Object>();
        for (Object ctx : contexts) if (ctx != null) queue.add(ctx);
        while (!queue.isEmpty()) {
            Object ctx = queue.poll();
            if (ctx == null || seenContexts.containsKey(ctx)) continue;
            seenContexts.put(ctx, Boolean.TRUE);
            Object factory = null;
            Method getBeanFactory = findMethod(ctx.getClass(), "getBeanFactory");
            if (getBeanFactory != null) {
                try {
                    factory = getBeanFactory.invoke(ctx);
                } catch (Throwable ignored) {
                }
            }
            if (factory == null && findFieldByName(ctx.getClass(), "singletonObjects") != null) factory = ctx;
            if (factory == null) factory = readFieldByName(ctx, "beanFactory");
            if (factory != null && !seenFactories.containsKey(factory)) {
                seenFactories.put(factory, Boolean.TRUE);
                factories.add(factory);
            }
            Object parent = invokeNoArg(ctx, "getParent");
            if (parent != null) queue.add(parent);
            Object parentFactory = factory == null ? null : invokeNoArg(factory, "getParentBeanFactory");
            if (parentFactory != null && !seenFactories.containsKey(parentFactory)) {
                seenFactories.put(parentFactory, Boolean.TRUE);
                factories.add(parentFactory);
            }
        }
        return factories;
    }

    private static Map<?, ?> readSingletonObjects(Object beanFactory) {
        Object raw = readFieldByName(beanFactory, "singletonObjects");
        return raw instanceof Map ? (Map<?, ?>) raw : null;
    }

    private static String[] findTargetBeanNames(Object beanFactory, Class<?> type) {
        Method method = findMethod(beanFactory.getClass(), "getBeanNamesForType",
                Class.class, boolean.class, boolean.class);
        if (method == null) return null;
        try {
            Object raw = method.invoke(beanFactory, type, Boolean.TRUE, Boolean.FALSE);
            return raw instanceof String[] ? (String[]) raw : new String[0];
        } catch (Throwable ignored) {
            return new String[0];
        }
    }

    private static boolean matchesTarget(Class<?> type, Class<?> targetClass, Object bean, boolean advisedBean) {
        if (targetClass != null) {
            if (targetClass == type) return true;
            if (type.isAssignableFrom(targetClass)) return true;
        }
        if (!advisedBean) return type.isAssignableFrom(bean.getClass());
        if (type.isInterface()) return type.isAssignableFrom(bean.getClass());
        return false;
    }

    private static Object findAdvisedSupport(Object bean) {
        if (bean == null) return null;
        if (Proxy.isProxyClass(bean.getClass())) {
            try {
                InvocationHandler handler = Proxy.getInvocationHandler(bean);
                Object support = advisedField(handler);
                if (support != null) return support;
            } catch (Throwable ignored) {
            }
        }
        Object support = advisedField(bean);
        if (support != null) return support;
        for (Class<?> cur = bean.getClass(); cur != null && cur != Object.class; cur = cur.getSuperclass()) {
            Field[] fields;
            try {
                fields = cur.getDeclaredFields();
            } catch (Throwable e) {
                continue;
            }
            for (Field field : fields) {
                if (Modifier.isStatic(field.getModifiers())) continue;
                String fieldName = field.getName();
                boolean callbackField = fieldName.startsWith("CGLIB$CALLBACK")
                        || fieldName.equals("callbacks")
                        || isNamed(field.getType(), "org.springframework.cglib.proxy.Callback")
                        || field.getType().isArray() && isNamed(field.getType().getComponentType(),
                                "org.springframework.cglib.proxy.Callback");
                if (!callbackField) continue;
                try {
                    field.setAccessible(true);
                    Object callback = field.get(bean);
                    Object found = advisedFromCallback(callback);
                    if (found != null) return found;
                } catch (Throwable ignored) {
                }
            }
        }
        return null;
    }

    private static Object advisedFromCallback(Object callback) {
        if (callback == null) return null;
        if (isInstanceNamed(callback.getClass(), ADVISED_SUPPORT)) return callback;
        if (callback instanceof Object[]) {
            for (Object part : (Object[]) callback) {
                Object found = advisedFromCallback(part);
                if (found != null) return found;
            }
            return null;
        }
        return advisedField(callback);
    }

    private static Object advisedField(Object holder) {
        if (holder == null) return null;
        if (isInstanceNamed(holder.getClass(), ADVISED_SUPPORT)) return holder;
        Object direct = readFieldByName(holder, "advised");
        if (direct != null && isInstanceNamed(direct.getClass(), ADVISED_SUPPORT)) return direct;
        for (Class<?> cur = holder.getClass(); cur != null && cur != Object.class; cur = cur.getSuperclass()) {
            Field[] fields;
            try {
                fields = cur.getDeclaredFields();
            } catch (Throwable e) {
                continue;
            }
            for (Field field : fields) {
                if (Modifier.isStatic(field.getModifiers())) continue;
                if (!isNamed(field.getType(), ADVISED_SUPPORT)) continue;
                try {
                    field.setAccessible(true);
                    Object value = field.get(holder);
                    if (value != null) return value;
                } catch (Throwable ignored) {
                }
            }
        }
        return null;
    }

    private static Class<?> targetClassOf(Object advisedSupport) {
        if (advisedSupport == null) return null;
        try {
            Object targetSource = invokeNoArg(advisedSupport, "getTargetSource");
            if (targetSource != null) {
                Object cls = invokeNoArg(targetSource, "getTargetClass");
                if (cls instanceof Class<?>) return (Class<?>) cls;
                Object isStatic = invokeNoArg(targetSource, "isStatic");
                if (Boolean.TRUE.equals(isStatic)) {
                    Object target = invokeNoArg(targetSource, "getTarget");
                    if (target != null) return target.getClass();
                }
            }
        } catch (Throwable ignored) {
        }
        try {
            Object cls = invokeNoArg(advisedSupport, "getTargetClass");
            if (cls instanceof Class<?>) return (Class<?>) cls;
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static Class<?> targetClassViaProxy(Object proxy) {
        try {
            Object targetSource = invokeNoArg(proxy, "getTargetSource");
            if (targetSource != null) {
                Object cls = invokeNoArg(targetSource, "getTargetClass");
                if (cls instanceof Class<?>) return (Class<?>) cls;
            }
        } catch (Throwable ignored) {
        }
        try {
            Object cls = invokeNoArg(proxy, "getTargetClass");
            if (cls instanceof Class<?>) return (Class<?>) cls;
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static List<Object> getAdvisors(Object advisedSupport) {
        List<Object> out = new ArrayList<Object>();
        try {
            Object raw = invokeNoArg(advisedSupport, "getAdvisors");
            if (raw instanceof Object[]) {
                for (Object item : (Object[]) raw) if (item != null) out.add(item);
            } else if (raw instanceof Iterable<?>) {
                for (Object item : (Iterable<?>) raw) if (item != null) out.add(item);
            }
        } catch (Throwable ignored) {
        }
        return out;
    }

    private static boolean anyTransactionAdvisor(List<Object> advisors) {
        for (Object advisor : advisors) {
            if (isTransactionAdvisor(advisor)) return true;
        }
        return false;
    }

    private static boolean advisorPresent(List<Object> advisors, Object candidate) {
        for (Object advisor : advisors) {
            if (advisor == candidate || isTransactionAdvisor(advisor)) return true;
        }
        return false;
    }

    private static boolean isTransactionAdvisor(Object advisor) {
        if (advisor == null) return false;
        Class<?> cls = advisor.getClass();
        if (hasTypeName(cls, BEAN_FACTORY_TX_ADVISOR) || hasTypeName(cls, TX_ADVISOR)) return true;
        Object advice = invokeNoArg(advisor, "getAdvice");
        return isTransactionInterceptor(advice);
    }

    private static boolean isTransactionInterceptor(Object advice) {
        if (advice == null) return false;
        Class<?> cls = advice.getClass();
        return hasTypeName(cls, TRANSACTION_INTERCEPTOR) || hasTypeName(cls, TRANSACTION_ASPECT_SUPPORT);
    }

    private static Object findTransactionAdvisor(Map<?, ?> singletons, Object beanFactory) {
        IdentityHashMap<Object, Boolean> seenFactories = new IdentityHashMap<Object, Boolean>();
        Object current = beanFactory;
        Map<?, ?> currentSingletons = singletons;
        while (currentSingletons != null || current != null) {
            if (currentSingletons != null) {
                Object preferred = currentSingletons.get(INTERNAL_TX_ADVISOR_BEAN);
                if (isTransactionAdvisorBean(preferred)) return preferred;
                try {
                    for (Map.Entry<?, ?> entry : currentSingletons.entrySet()) {
                        Object value = entry.getValue();
                        if (isTransactionAdvisorBean(value)) return value;
                    }
                } catch (Throwable ignored) {
                }
            }
            if (current == null || seenFactories.containsKey(current)) break;
            seenFactories.put(current, Boolean.TRUE);
            current = invokeNoArg(current, "getParentBeanFactory");
            currentSingletons = current == null ? null : readSingletonObjects(current);
        }
        return null;
    }

    private static boolean isTransactionAdvisorBean(Object value) {
        if (value == null) return false;
        Class<?> cls = value.getClass();
        return hasTypeName(cls, BEAN_FACTORY_TX_ADVISOR) || hasTypeName(cls, TX_ADVISOR);
    }

    private static void addAdvisor(Object advisedSupport, Object advisor) throws Throwable {
        Method method = null;
        for (Class<?> cur = advisedSupport.getClass(); cur != null && cur != Object.class; cur = cur.getSuperclass()) {
            try {
                for (Method candidate : cur.getDeclaredMethods()) {
                    if (!"addAdvisor".equals(candidate.getName())) continue;
                    Class<?>[] params = candidate.getParameterTypes();
                    if (params.length == 1 && params[0].isAssignableFrom(advisor.getClass())) {
                        method = candidate;
                        break;
                    }
                }
            } catch (Throwable ignored) {
            }
            if (method != null) break;
        }
        if (method == null) {
            for (Method candidate : advisedSupport.getClass().getMethods()) {
                if (!"addAdvisor".equals(candidate.getName())) continue;
                Class<?>[] params = candidate.getParameterTypes();
                if (params.length == 1 && params[0].isAssignableFrom(advisor.getClass())) {
                    method = candidate;
                    break;
                }
            }
        }
        if (method == null) throw new NoSuchMethodException("AdvisedSupport.addAdvisor(Advisor)");
        method.setAccessible(true);
        try {
            method.invoke(advisedSupport, advisor);
        } catch (InvocationTargetException e) {
            throw e.getCause() != null ? e.getCause() : e;
        }
    }

    private static void collectTransactionSources(Object advisor, List<Object> out,
                                                  IdentityHashMap<Object, Boolean> seen) {
        if (advisor == null) return;
        Object direct = readFieldByName(advisor, "transactionAttributeSource");
        addTransactionSource(direct, out, seen);
        Object interceptor = readFieldByName(advisor, "transactionInterceptor");
        if (interceptor != null) collectSourcesFromAdvice(interceptor, out, seen);
        Object advice = invokeNoArg(advisor, "getAdvice");
        if (advice != null) collectSourcesFromAdvice(advice, out, seen);
    }

    private static void collectSourcesFromAdvice(Object advice, List<Object> out,
                                                 IdentityHashMap<Object, Boolean> seen) {
        if (advice == null) return;
        addTransactionSource(advice, out, seen);
        Object direct = readFieldByName(advice, "transactionAttributeSource");
        addTransactionSource(direct, out, seen);
        Method getter = findMethod(advice.getClass(), "getTransactionAttributeSource");
        if (getter != null) {
            try {
                addTransactionSource(getter.invoke(advice), out, seen);
            } catch (Throwable ignored) {
            }
        }
    }

    private static void addTransactionSource(Object source, List<Object> out,
                                             IdentityHashMap<Object, Boolean> seen) {
        if (source == null || !implementsNamed(source.getClass(), TRANSACTION_ATTRIBUTE_SOURCE)) return;
        if (seen.containsKey(source)) return;
        seen.put(source, Boolean.TRUE);
        out.add(source);
    }

    private static int clearAttributeCacheForTarget(Object source, Class<?> type) throws Exception {
        Field field = findFieldByName(source.getClass(), "attributeCache");
        if (field == null) {
            if (hasTypeName(source.getClass(), ABSTRACT_TRANSACTION_ATTRIBUTE_SOURCE)) {
                throw new NoSuchFieldException("attributeCache on " + source.getClass().getName());
            }
            return 0;
        }
        field.setAccessible(true);
        Object raw = field.get(source);
        if (!(raw instanceof Map<?, ?>)) return 0;
        Map<?, ?> cache = (Map<?, ?>) raw;
        List<Object> remove = new ArrayList<Object>();
        try {
            for (Object key : new ArrayList<Object>(cache.keySet())) {
                if (cacheKeyMatchesTarget(key, type)) remove.add(key);
            }
        } catch (Throwable e) {
            throw new IllegalStateException("read transaction attribute cache failed: " + rootMessage(e), e);
        }
        for (Object key : remove) cache.remove(key);
        return remove.size();
    }

    private static void prefillAttributeCache(Object source, Class<?> type) throws Throwable {
        Class<?> sourceInterface = findNamedType(source.getClass(), TRANSACTION_ATTRIBUTE_SOURCE, false);
        if (sourceInterface == null) {
            throw new NoSuchMethodException("TransactionAttributeSource interface not found on "
                    + source.getClass().getName());
        }
        Method getAttribute = sourceInterface.getMethod("getTransactionAttribute", Method.class, Class.class);
        for (Method method : type.getMethods()) {
            if (Modifier.isStatic(method.getModifiers())) continue;
            if (method.getDeclaringClass() == Object.class) continue;
            try {
                getAttribute.invoke(source, method, type);
            } catch (InvocationTargetException e) {
                throw e.getCause() != null ? e.getCause() : e;
            }
        }
    }

    private static boolean cacheKeyMatchesTarget(Object key, Class<?> type) {
        if (key == null || type == null) return false;
        if (key instanceof Class<?>) {
            Class<?> cls = (Class<?>) key;
            return cls == type || type.isAssignableFrom(cls);
        }
        if (key instanceof Method) {
            Class<?> declaring = ((Method) key).getDeclaringClass();
            return methodDeclaringClassMatches(declaring, type);
        }
        Object targetClass = readFieldByName(key, "targetClass");
        if (targetClass instanceof Class<?>) {
            Class<?> cls = (Class<?>) targetClass;
            if (cls == type || type.isAssignableFrom(cls)) return true;
        }
        Object method = readFieldByName(key, "method");
        if (method instanceof Method) {
            Class<?> declaring = ((Method) method).getDeclaringClass();
            if (methodDeclaringClassMatches(declaring, type)) {
                if (targetClass == null) return true;
                if (targetClass instanceof Class<?>) return false;
            }
        }
        return false;
    }

    private static boolean methodDeclaringClassMatches(Class<?> declaring, Class<?> type) {
        if (declaring == null || type == null) return false;
        if (declaring == type) return true;
        if (type.isAssignableFrom(declaring)) return true;
        return declaring.isInterface() && declaring.isAssignableFrom(type);
    }

    private static void clearMethodChainCache(Object advisedSupport) throws Throwable {
        if (advisedSupport == null) return;
        Field cacheField = findFieldByName(advisedSupport.getClass(), "methodCache");
        if (cacheField != null) {
            cacheField.setAccessible(true);
            Object raw = cacheField.get(advisedSupport);
            if (raw instanceof Map<?, ?>) {
                ((Map<?, ?>) raw).clear();
                return;
            }
        }
        Method adviceChanged = findMethod(advisedSupport.getClass(), "adviceChanged");
        if (adviceChanged == null) throw new NoSuchMethodException("AdvisedSupport.adviceChanged()");
        adviceChanged.setAccessible(true);
        try {
            adviceChanged.invoke(advisedSupport);
        } catch (InvocationTargetException e) {
            throw e.getCause() != null ? e.getCause() : e;
        }
    }

    private static void clearTargetFrameworkCaches(Class<?> type, ClassLoader beanLoader,
                                                   List<Object> contexts) throws Exception {
        ClassLoader[] loaders = cacheLoaders(type, beanLoader, contexts);
        Exception failure = null;
        boolean springCachesCleared = false;
        for (ClassLoader loader : loaders) {
            if (loadClassQuietly("org.springframework.util.ReflectionUtils", loader) == null) continue;
            try {
                SpringRefresher.FrameworkCacheRefresher.clearSpringCaches(loader);
                springCachesCleared = true;
                failure = null;
                break;
            } catch (Exception e) {
                failure = e;
            } catch (Throwable e) {
                failure = new IllegalStateException(rootMessage(e), e);
            }
        }
        if (!springCachesCleared) {
            if (failure != null) throw failure;
            throw new ClassNotFoundException("org.springframework.util.ReflectionUtils");
        }
        clearAnnotationScannerCache(type, beanLoader, contexts);
        clearMethodMapCache("org.springframework.util.ClassUtils", "interfaceMethodCache",
                type, loaders);
        clearMethodMapCache("org.springframework.aop.support.AopUtils", "specificMethodCache",
                type, loaders);
        clearMethodMapCache("org.springframework.core.BridgeMethodResolver", "cache",
                type, loaders);
    }

    private static void clearMethodMapCache(String className, String fieldName, Class<?> type,
                                            ClassLoader[] loaders) {
        Class<?> cacheClass = null;
        for (ClassLoader loader : loaders) {
            cacheClass = loadClassQuietly(className, loader);
            if (cacheClass != null) break;
        }
        if (cacheClass == null) return;
        try {
            Field field = findFieldByName(cacheClass, fieldName);
            if (field == null || !Modifier.isStatic(field.getModifiers())) return;
            field.setAccessible(true);
            Object raw = field.get(null);
            if (!(raw instanceof Map<?, ?>)) return;
            Map<?, ?> map = (Map<?, ?>) raw;
            List<Object> remove = new ArrayList<Object>();
            for (Map.Entry<?, ?> entry : new ArrayList<Map.Entry<?, ?>>(map.entrySet())) {
                if (methodCacheKeyMatches(entry.getKey(), type)
                        || methodCacheKeyMatches(entry.getValue(), type)) {
                    remove.add(entry.getKey());
                }
            }
            for (Object key : remove) map.remove(key);
        } catch (Throwable ignored) {
        }
    }

    private static boolean methodCacheKeyMatches(Object value, Class<?> type) {
        if (value instanceof Method) {
            return methodDeclaringClassMatches(((Method) value).getDeclaringClass(), type);
        }
        if (value instanceof Class<?>) {
            Class<?> cls = (Class<?>) value;
            return cls == type || type.isAssignableFrom(cls);
        }
        return false;
    }

    private static ClassLoader[] cacheLoaders(Class<?> type, ClassLoader beanLoader, List<Object> contexts) {
        List<ClassLoader> loaders = new ArrayList<ClassLoader>();
        addLoader(loaders, type == null ? null : type.getClassLoader());
        addLoader(loaders, beanLoader);
        addLoader(loaders, Thread.currentThread().getContextClassLoader());
        addLoader(loaders, TransactionChanges.class.getClassLoader());
        if (contexts != null) {
            for (Object ctx : contexts) {
                if (ctx == null) continue;
                addLoader(loaders, ctx.getClass().getClassLoader());
            }
        }
        return loaders.toArray(new ClassLoader[0]);
    }

    private static void addLoader(List<ClassLoader> loaders, ClassLoader loader) {
        if (loader == null) return;
        for (ClassLoader existing : loaders) {
            if (existing == loader) return;
        }
        loaders.add(loader);
    }

    private static void clearAnnotationScannerCache(Class<?> type, ClassLoader beanLoader, List<Object> contexts) {
        ClassLoader[] loaders = cacheLoaders(type, beanLoader, contexts);
        Class<?> scanner = null;
        for (ClassLoader loader : loaders) {
            scanner = loadClassQuietly(ANNOTATION_SCANNER, loader);
            if (scanner != null) break;
        }
        if (scanner == null) return;
        clearAnnotationMap(scanner, "declaredAnnotationCache", type);
        clearAnnotationMap(scanner, "baseTypeMethodsCache", type);
    }

    private static void clearAnnotationMap(Class<?> scanner, String fieldName, Class<?> type) {
        try {
            Field field = findFieldByName(scanner, fieldName);
            if (field == null) return;
            field.setAccessible(true);
            Object raw = field.get(null);
            if (!(raw instanceof Map<?, ?>)) return;
            Map<?, ?> map = (Map<?, ?>) raw;
            List<Object> remove = new ArrayList<Object>();
            for (Object key : new ArrayList<Object>(map.keySet())) {
                if (key instanceof Class<?> && key == type) {
                    remove.add(key);
                } else if (key instanceof Method) {
                    Class<?> declaring = ((Method) key).getDeclaringClass();
                    if (declaring == type) remove.add(key);
                } else if (key instanceof Annotation) {
                    Class<? extends Annotation> annotationType = ((Annotation) key).annotationType();
                    if (annotationType == type) remove.add(key);
                }
            }
            for (Object key : remove) map.remove(key);
        } catch (Throwable ignored) {
        }
    }

    private static Class<?> loadClassQuietly(String name, ClassLoader loader) {
        if (loader == null) return null;
        try {
            return Class.forName(name, false, loader);
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static boolean hasTransactionalAnnotation(Class<?> type) {
        IdentityHashMap<Class<?>, Boolean> visited = new IdentityHashMap<Class<?>, Boolean>();
        return elementHasTransactional(type, visited) || hierarchyHasTransactional(type, visited);
    }

    private static boolean hierarchyHasTransactional(Class<?> type, IdentityHashMap<Class<?>, Boolean> visited) {
        if (type == null || type == Object.class) return false;
        if (visited.containsKey(type)) return false;
        visited.put(type, Boolean.TRUE);
        Class<?> superClass = type.getSuperclass();
        if (superClass != null && elementHasTransactional(superClass, visited)) return true;
        if (superClass != null && superClass != Object.class && hierarchyHasTransactional(superClass, visited)) return true;
        try {
            Class<?>[] interfaces = type.getInterfaces();
            for (Class<?> iface : interfaces) {
                if (iface == null) continue;
                if (elementHasTransactional(iface, visited)) return true;
                if (hierarchyHasTransactional(iface, visited)) return true;
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    private static boolean elementHasTransactional(AnnotatedElement element,
                                                   IdentityHashMap<Class<?>, Boolean> visited) {
        if (element == null) return false;
        try {
            Annotation[] annotations = element.getDeclaredAnnotations();
            for (Annotation annotation : annotations) {
                Class<? extends Annotation> annotationType = annotation.annotationType();
                if (TRANSACTIONAL.equals(annotationType.getName())) return true;
                if (annotationMetaHasTransactional(annotationType, visited)) return true;
            }
        } catch (Throwable ignored) {
        }
        if (element instanceof Class<?>) {
            Class<?> cls = (Class<?>) element;
            try {
                Method[] methods = cls.getDeclaredMethods();
                for (Method method : methods) {
                    if (elementHasTransactional(method, visited)) return true;
                }
            } catch (Throwable ignored) {
            }
        }
        return false;
    }

    private static boolean annotationMetaHasTransactional(Class<? extends Annotation> annotationType,
                                                          IdentityHashMap<Class<?>, Boolean> visited) {
        if (annotationType == null) return false;
        String name = annotationType.getName();
        if (name.startsWith("java.lang.annotation.")) return false;
        if (visited.containsKey(annotationType)) return false;
        visited.put(annotationType, Boolean.TRUE);
        try {
            Annotation[] meta = annotationType.getDeclaredAnnotations();
            for (Annotation annotation : meta) {
                Class<? extends Annotation> metaType = annotation.annotationType();
                if (TRANSACTIONAL.equals(metaType.getName())) return true;
                if (annotationMetaHasTransactional(metaType, visited)) return true;
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    private static boolean proxyHasTransactionAdvisor(Object proxy) {
        try {
            Object raw = invokeNoArg(proxy, "getAdvisors");
            if (raw instanceof Object[]) {
                for (Object advisor : (Object[]) raw) {
                    if (isTransactionAdvisor(advisor)) return true;
                }
            }
        } catch (Throwable ignored) {
        }
        return false;
    }

    private static boolean implementsNamed(Class<?> cls, String name) {
        return findNamedType(cls, name, false) != null;
    }

    private static boolean isInstanceNamed(Class<?> cls, String name) {
        return hasTypeName(cls, name);
    }

    private static boolean isNamed(Class<?> cls, String name) {
        return name.equals(cls.getName());
    }

    private static boolean hasTypeName(Class<?> cls, String name) {
        return findNamedType(cls, name, true) != null;
    }

    private static Class<?> findNamedType(Class<?> cls, String name, boolean includeClassItself) {
        if (cls == null) return null;
        IdentityHashMap<Class<?>, Boolean> visited = new IdentityHashMap<Class<?>, Boolean>();
        Deque<Class<?>> queue = new ArrayDeque<Class<?>>();
        queue.add(cls);
        while (!queue.isEmpty()) {
            Class<?> cur = queue.poll();
            if (cur == null || visited.containsKey(cur)) continue;
            visited.put(cur, Boolean.TRUE);
            if (name.equals(cur.getName()) && (includeClassItself || cur != cls)) return cur;
            Class<?> superClass = cur.getSuperclass();
            if (superClass != null) queue.add(superClass);
            try {
                for (Class<?> iface : cur.getInterfaces()) queue.add(iface);
            } catch (Throwable ignored) {
            }
        }
        return null;
    }

    private static Object invokeNoArg(Object target, String methodName) {
        if (target == null) return null;
        Method method = findMethod(target.getClass(), methodName);
        if (method == null) return null;
        try {
            return method.invoke(target);
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static Method findMethod(Class<?> cls, String name, Class<?>... params) {
        if (cls == null) return null;
        try {
            Method method = cls.getMethod(name, params);
            return method;
        } catch (Throwable ignored) {
        }
        for (Class<?> cur = cls; cur != null && cur != Object.class; cur = cur.getSuperclass()) {
            try {
                Method method = cur.getDeclaredMethod(name, params);
                method.setAccessible(true);
                return method;
            } catch (Throwable ignored) {
            }
            try {
                for (Method candidate : cur.getDeclaredMethods()) {
                    if (!name.equals(candidate.getName())) continue;
                    Class<?>[] candidateParams = candidate.getParameterTypes();
                    if (candidateParams.length != params.length) continue;
                    boolean compatible = true;
                    for (int i = 0; i < params.length; i++) {
                        if (!candidateParams[i].isAssignableFrom(params[i])
                                && !params[i].isAssignableFrom(candidateParams[i])) {
                            compatible = false;
                            break;
                        }
                    }
                    if (!compatible) continue;
                    candidate.setAccessible(true);
                    return candidate;
                }
            } catch (Throwable ignored) {
            }
        }
        try {
            for (Class<?> iface : cls.getInterfaces()) {
                Method method = findMethod(iface, name, params);
                if (method != null) return method;
            }
        } catch (Throwable ignored) {
        }
        return null;
    }

    private static Field findFieldByName(Class<?> cls, String name) {
        if (cls == null || name == null) return null;
        for (Class<?> cur = cls; cur != null && cur != Object.class; cur = cur.getSuperclass()) {
            try {
                Field field = cur.getDeclaredField(name);
                field.setAccessible(true);
                return field;
            } catch (Throwable ignored) {
            }
            try {
                for (Field candidate : cur.getDeclaredFields()) {
                    if (!name.equals(candidate.getName())) continue;
                    candidate.setAccessible(true);
                    return candidate;
                }
            } catch (Throwable ignored) {
            }
        }
        return null;
    }

    private static Object readFieldByName(Object target, String name) {
        if (target == null) return null;
        Field field = findFieldByName(target.getClass(), name);
        if (field == null) return null;
        try {
            return field.get(target);
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static String rootMessage(Throwable error) {
        Throwable cur = error;
        while (cur instanceof InvocationTargetException && ((InvocationTargetException) cur).getCause() != null) {
            cur = ((InvocationTargetException) cur).getCause();
        }
        String message = cur.getMessage();
        if (message == null || message.isEmpty()) return cur.getClass().getName();
        return cur.getClass().getSimpleName() + ": " + message;
    }
}
