package dev.echo.agent;

import java.lang.annotation.Annotation;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.lang.reflect.Proxy;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * 已加载类重定义成功后的 MyBatis 3.5.17 增量刷新入口。
 *
 * <p>只通过反射访问 Spring / MyBatis，不依赖外部库，不执行 SQL，也不替换
 * SqlSessionFactory / Configuration 实例：</p>
 * <ul>
 *   <li>实体类变化：只按目标类型移除 DefaultReflectorFactory.reflectorMap 中的反射缓存，
 *       让后续自动映射重新构建 Reflector；不再扫描全部 mappedStatements / resultMaps，
 *       也不清空或改写已有 MappedStatement。</li>
 *   <li>Mapper 接口新增注解语句：只为缺失的注解方法补注册 statement（原生
 *       MapperAnnotationBuilder 解析），不重复注册旧 SQL；成功后清空目标 Mapper
 *       的 methodCache。失败时回滚本次新增项，已有 statement 保持不变。</li>
 *   <li>Mapper 代理重绑定：注册新方法成功后，只针对 Spring 中该类型已有单例的直接
 *       MyBatis JDK 代理，取 beanFactory.getDependentBeans 中已创建的依赖 Bean（必要时
 *       解包静态 Spring 代理目标），把直接持有旧代理的非 static 非 final 字段替换为
 *       使用全新轻量 ClassLoader、原 InvocationHandler、原接口列表生成的新代理，
 *       以绕开 JDK 代理类缓存并保持同一 SqlSession。不替换 Spring 单例 Bean 本身；
 *       final / static / 无法覆盖或 Spring 未管理的旧引用会明确报告需手动重启。</li>
 * </ul>
 *
 * <p>限制：MyBatis-Plus 的 TableInfo / 自动注入 CRUD 不在 MyBatis 核心缓存范围内，
 * 涉及 MyBatis-Plus 生成的 CRUD 变化不会宣称成功，会返回 ERR 并提示手动重启。</p>
 */
final class MyBatisChanges {
    private static final String[] STATEMENT_ANNOTATIONS = new String[] {
        "org.apache.ibatis.annotations.Select",
        "org.apache.ibatis.annotations.Update",
        "org.apache.ibatis.annotations.Insert",
        "org.apache.ibatis.annotations.Delete",
        "org.apache.ibatis.annotations.SelectProvider",
        "org.apache.ibatis.annotations.UpdateProvider",
        "org.apache.ibatis.annotations.InsertProvider",
        "org.apache.ibatis.annotations.DeleteProvider"
    };
    private static final String RESULT_MAP_ANNOTATION = "org.apache.ibatis.annotations.ResultMap";
    private static final String[] MP_BASE_MAPPERS = new String[] {
        "com.baomidou.mybatisplus.core.mapper.BaseMapper",
        "com.baomidou.mybatisplus.mapper.BaseMapper"
    };

    private MyBatisChanges() {
    }

    /**
     * 在 {@code type} 重定义成功后刷新当前 Spring 上下文中的 MyBatis 缓存/注解映射。
     *
     * @param type 已重定义的目标类（实体类或 Mapper 接口）
     * @param contexts 活跃 Spring 上下文列表，可为空
     * @return "" 表示与 MyBatis 无关；"OK:说明" 表示已刷新；"ERR:说明" 表示失败或需手动重启
     */
    static String refresh(Class<?> type, List<Object> contexts) {
        if (type == null || contexts == null || contexts.isEmpty()) return "";
        if (type.isPrimitive() || type.isArray() || type.getClassLoader() == null) return "";

        Set<Object> seenFactories = Collections.newSetFromMap(new IdentityHashMap<Object, Boolean>());
        List<String> successes = new ArrayList<String>();
        List<String> failures = new ArrayList<String>();
        boolean relevant = false;

        for (Object ctx : contexts) {
            if (ctx == null) continue;
            List<Object> factories;
            try {
                factories = findSingletonSqlSessionFactories(ctx);
            } catch (Throwable e) {
                failures.add("Spring context query failed: " + rootMessage(e));
                continue;
            }
            for (Object factory : factories) {
                if (factory == null || !seenFactories.add(factory)) continue;
                Object configuration;
                try {
                    configuration = invokeNoArg(factory, "getConfiguration");
                } catch (Throwable e) {
                    failures.add("SqlSessionFactory.getConfiguration failed: " + rootMessage(e));
                    continue;
                }
                if (configuration == null) continue;
                try {
                    Map<?, ?> knownMappers = castMap(fieldValue(configuration, "mapperRegistry", "knownMappers"));
                    if (isMapperTarget(type, configuration, knownMappers)) {
                        MapperOutcome outcome = refreshMapper(configuration, type, knownMappers, contexts);
                        if (outcome.relevant) {
                            relevant = true;
                            if (outcome.failure != null) failures.add(outcome.failure);
                            else successes.add(outcome.message);
                        }
                    } else {
                        EntityOutcome outcome = refreshEntity(configuration, type);
                        if (outcome.relevant) {
                            relevant = true;
                            if (outcome.failure != null) failures.add(outcome.failure);
                            else successes.add(outcome.message);
                        }
                    }
                } catch (Throwable e) {
                    relevant = true;
                    failures.add("MyBatis refresh failed for " + type.getName() + ": " + rootMessage(e));
                }
            }
        }

        if (!failures.isEmpty()) {
            StringBuilder sb = new StringBuilder("ERR:");
            if (!successes.isEmpty()) sb.append("partial; ");
            sb.append(join(failures, "; "));
            if (!successes.isEmpty()) sb.append(" (updated: ").append(join(successes, "; ")).append(")");
            return sb.toString();
        }
        if (!relevant) return "";
        return "OK:" + join(successes, "; ");
    }

    /**
     * 只取已经实例化的单例 SqlSessionFactory：查询时禁止 Spring 主动初始化懒加载 Bean，
     * 并对命中名称再次检查 lazyInit + 单例缓存，避免触发未创建 Bean。
     */
    private static List<Object> findSingletonSqlSessionFactories(Object ctx) throws Exception {
        List<Object> out = new ArrayList<Object>();
        ClassLoader loader = ctx.getClass().getClassLoader();
        Class<?> factoryType;
        try {
            factoryType = Class.forName("org.apache.ibatis.session.SqlSessionFactory", false, loader);
        } catch (Throwable missing) {
            return out;
        }

        Object beanFactory = null;
        try {
            Method getBeanFactory = findMethod(ctx.getClass(), "getBeanFactory");
            if (getBeanFactory != null) {
                getBeanFactory.setAccessible(true);
                beanFactory = getBeanFactory.invoke(ctx);
            }
        } catch (Throwable ignored) {
            // 非 Spring 上下文或无法取得 BeanFactory 时继续尝试上下文自身的 ListableBeanFactory 方法。
        }
        Object queryTarget = beanFactory != null ? beanFactory : ctx;
        Method namesMethod = findMethod(queryTarget.getClass(), "getBeanNamesForType",
                Class.class, boolean.class, boolean.class);
        if (namesMethod == null) {
            namesMethod = findMethod(queryTarget.getClass(), "getBeanNamesForType", Class.class);
        }
        if (namesMethod == null) return out;

        Object rawNames;
        try {
            if (namesMethod.getParameterTypes().length == 3) {
                rawNames = namesMethod.invoke(queryTarget, factoryType, Boolean.FALSE, Boolean.FALSE);
            } else {
                rawNames = namesMethod.invoke(queryTarget, factoryType);
            }
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause() != null ? e.getCause() : e;
            throw new Exception("getBeanNamesForType failed: " + rootMessage(cause), cause);
        }
        if (!(rawNames instanceof String[])) return out;

        for (String name : (String[]) rawNames) {
            if (name == null || name.isEmpty()) continue;
            if (isUncreatedLazyBean(beanFactory != null ? beanFactory : queryTarget, name)) continue;
            Method getBean = findMethod(queryTarget.getClass(), "getBean", String.class);
            if (getBean == null) getBean = findMethod(ctx.getClass(), "getBean", String.class);
            if (getBean == null) continue;
            Object bean;
            try {
                bean = getBean.invoke(queryTarget, name);
            } catch (InvocationTargetException e) {
                Throwable cause = e.getCause() != null ? e.getCause() : e;
                throw new Exception("getBean(" + name + ") failed: " + rootMessage(cause), cause);
            }
            if (factoryType.isInstance(bean)) out.add(bean);
        }
        return out;
    }

    /** 懒加载且尚未出现在单例缓存中的 Bean 直接跳过，绝不因 getBean 被创建。 */
    private static boolean isUncreatedLazyBean(Object beanFactory, String name) {
        try {
            Method getSingleton = findMethod(beanFactory.getClass(), "getSingleton", String.class);
            if (getSingleton == null) return false;
            if (getSingleton.invoke(beanFactory, name) != null) return false;
            try {
                if (getSingleton.invoke(beanFactory, "&" + name) != null) return false;
            } catch (Throwable ignored) {
                // 某些 BeanFactory 不接受 & 前缀，忽略即可。
            }
            Method getBeanDefinition = findMethod(beanFactory.getClass(), "getBeanDefinition", String.class);
            if (getBeanDefinition == null) return false;
            Object definition = getBeanDefinition.invoke(beanFactory, name);
            if (definition == null) return false;
            Method isLazyInit = findMethod(definition.getClass(), "isLazyInit");
            return isLazyInit != null && Boolean.TRUE.equals(isLazyInit.invoke(definition));
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static boolean isMapperTarget(Class<?> type, Object configuration, Map<?, ?> knownMappers) {
        if (knownMappers != null && knownMappers.containsKey(type)) return true;
        if (!type.isInterface()) return false;
        Map<?, ?> mappedStatements = mapField(configuration, "mappedStatements");
        if (mappedStatements == null) return false;
        String prefix = type.getName() + ".";
        for (Object key : mappedStatements.keySet()) {
            if (key instanceof String && ((String) key).startsWith(prefix)) return true;
        }
        return false;
    }

    /** 处理 Mapper 接口：只为缺失的注解方法补注册 statement，避免重复注册旧 SQL。 */
    private static MapperOutcome refreshMapper(Object configuration, Class<?> mapperType,
                                               Map<?, ?> knownMappers,
                                               List<Object> contexts) throws Exception {
        Map<?, ?> mappedStatements = mapField(configuration, "mappedStatements");
        if (mappedStatements == null) {
            return MapperOutcome.fail("MyBatis Configuration.mappedStatements not found");
        }
        List<Method> newMethods = new ArrayList<Method>();
        Map<String, Method> byId = new LinkedHashMap<String, Method>();
        List<String> unsupported = new ArrayList<String>();
        for (Method method : mapperType.getMethods()) {
            if (method.isBridge() || method.isDefault() || Modifier.isStatic(method.getModifiers())) continue;
            String id = mapperType.getName() + "." + method.getName();
            if (mappedStatements.containsKey(id)) continue;
            if (hasStatementAnnotation(method)) {
                Method previous = byId.put(id, method);
                if (previous != null) {
                    unsupported.add("overloaded mapper method " + method.getName());
                } else {
                    newMethods.add(method);
                }
            } else {
                unsupported.add("method " + method.getName() + " has no MyBatis statement annotation");
            }
        }

        if (!unsupported.isEmpty()) {
            return MapperOutcome.fail("Unsupported mapper changes in " + mapperType.getName() + ": "
                    + join(unsupported, ", ") + "; manual restart required");
        }
        if (newMethods.isEmpty()) {
            int cleared = clearMapperMethodCache(knownMappers, mapperType);
            if (cleared > 0) {
                return MapperOutcome.success("cleared Mapper methodCache(" + cleared + ") for " + mapperType.getName());
            }
            return MapperOutcome.irrelevant();
        }

        int added = parseNewMapperMethods(configuration, mapperType, newMethods);
        int cleared = clearMapperMethodCache(knownMappers, mapperType);
        String message = "registered " + added + " new MyBatis statement(s) for " + mapperType.getName();
        if (cleared > 0) message += ", cleared Mapper methodCache(" + cleared + ")";
        if (extendsMyBatisPlusBaseMapper(mapperType)) {
            message += "; limitation: MyBatis-Plus generated CRUD/TableInfo is not refreshed, "
                    + "changes to generated CRUD require manual restart";
        }
        RebindResult rebind = rebindMapperProxies(contexts, mapperType, newMethods);
        if (rebind.failure != null) {
            return MapperOutcome.fail(message + "; " + rebind.failure);
        }
        if (rebind.note != null && !rebind.note.isEmpty()) {
            message += "; " + rebind.note;
        }
        return MapperOutcome.success(message);
    }

    /**
     * 只重绑定 Spring 中已存在的该 Mapper 单例直接 JDK 代理所被依赖的字段。
     * 新代理复用原 InvocationHandler（保持同一 SqlSession / 已有查询）与原接口列表，
     * 但使用新的轻量 ClassLoader，避免 JDK Proxy 按 loader + interfaces 缓存旧代理类。
     */
    private static RebindResult rebindMapperProxies(List<Object> contexts, Class<?> mapperType,
                                                    List<Method> newMethods) {
        if (contexts == null || contexts.isEmpty()) {
            return RebindResult.note("no active Spring context; existing mapper references outside Spring "
                    + "were not rebound and require manual restart");
        }
        try {
            List<MapperProxyTarget> targets = new ArrayList<MapperProxyTarget>();
            Map<Object, MapperProxyTarget> byHandler = new IdentityHashMap<Object, MapperProxyTarget>();
            List<String> limitations = new ArrayList<String>();
            List<String> notices = new ArrayList<String>();
            Set<Object> seenContexts = Collections.newSetFromMap(new IdentityHashMap<Object, Boolean>());

            for (Object ctx : contexts) {
                if (ctx == null || !seenContexts.add(ctx)) continue;
                Object beanFactory = beanFactoryOf(ctx);
                Object source = beanFactory != null ? beanFactory : ctx;
                LinkedHashSet<String> candidateNames = new LinkedHashSet<String>();
                Object beanNames = beanNamesForType(source, mapperType);
                if (beanNames instanceof String[]) {
                    for (String name : (String[]) beanNames) {
                        if (name != null && !name.isEmpty()) candidateNames.add(name);
                    }
                } else if (beanNames instanceof Collection) {
                    for (Object name : (Collection<?>) beanNames) {
                        if (name instanceof String && !((String) name).isEmpty()) {
                            candidateNames.add((String) name);
                        }
                    }
                }
                List<String> singletonNames = singletonNames(source);
                for (String name : singletonNames) {
                    Object raw;
                    try {
                        raw = getSingleton(source, name);
                    } catch (Throwable ignored) {
                        raw = null;
                    }
                    if (raw != null && mapperType.isInstance(raw)) candidateNames.add(name);
                }

                for (String beanName : candidateNames) {
                    Object registry = beanFactory != null ? beanFactory : source;
                    if (!isExistingSingleton(registry, beanName)) continue;
                    Object bean;
                    try {
                        bean = invokeString(source, "getBean", beanName);
                    } catch (Throwable e) {
                        limitations.add("cannot resolve existing bean '" + beanName + "': " + rootMessage(e));
                        continue;
                    }
                    if (bean == null || !mapperType.isInstance(bean)) continue;
                    if (!isDirectMyBatisMapperProxy(bean, mapperType)) {
                        limitations.add("Spring singleton bean '" + beanName
                                + "' is not a direct MyBatis JDK proxy");
                        continue;
                    }
                    Object handler = Proxy.getInvocationHandler(bean);
                    MapperProxyTarget target = byHandler.get(handler);
                    if (target == null) {
                        target = new MapperProxyTarget(handler, bean);
                        byHandler.put(handler, target);
                        targets.add(target);
                    }
                    target.addBeanRef(registry, beanName);
                }
            }

            if (targets.isEmpty()) {
                if (!limitations.isEmpty()) {
                    return RebindResult.fail("existing mapper proxy references could not be rebound: "
                            + join(limitations, ", ") + "; manual restart required");
                }
                return RebindResult.note("no existing Spring singleton direct MyBatis JDK proxy found for "
                        + mapperType.getName()
                        + "; references outside Spring (if any) were not rebound and require manual restart");
            }

            int totalFields = 0;
            Set<Object> touchedBeans = Collections.newSetFromMap(new IdentityHashMap<Object, Boolean>());
            for (MapperProxyTarget target : targets) {
                Object newProxy;
                try {
                    newProxy = createRefreshedProxy(target.originalProxy, target.handler, mapperType, newMethods);
                } catch (Throwable e) {
                    return RebindResult.fail("failed to create refreshed MyBatis JDK proxy for "
                            + mapperType.getName() + ": " + rootMessage(e) + "; manual restart required");
                }
                for (BeanRef beanRef : target.beanRefs) {
                    String[] dependentNames = dependentBeans(beanRef.beanFactory, beanRef.beanName);
                    if (dependentNames == null) {
                        notices.add("cannot query dependent beans of '" + beanRef.beanName
                                + "'; references outside rebound fields require manual restart");
                        continue;
                    }
                    Set<String> seenDependentNames = new LinkedHashSet<String>();
                    for (String dependentName : dependentNames) {
                        if (dependentName == null || dependentName.isEmpty()) continue;
                        if (dependentName.equals(beanRef.beanName)) continue;
                        if (!seenDependentNames.add(dependentName)) continue;
                        Object dependentBean = existingBeanProduct(beanRef.beanFactory, dependentName);
                        if (dependentBean == null) {
                            notices.add("dependent bean '" + dependentName
                                    + "' was not created; references resolved later require manual restart");
                            continue;
                        }
                        Object scanTarget = dependentBean;
                        if (isSpringAdvised(dependentBean)) {
                            scanTarget = unwrapStaticSpringTarget(dependentBean);
                            if (scanTarget == null) {
                                limitations.add("dependent bean '" + dependentName
                                        + "' is a non-static Spring proxy; fields were not rebound");
                                continue;
                            }
                        }
                        int changed = replaceMapperFields(scanTarget, target.handler, mapperType,
                                newProxy, dependentName, limitations);
                        if (changed > 0) {
                            totalFields += changed;
                            touchedBeans.add(scanTarget);
                        }
                    }
                }
            }

            String summary = "rebound " + totalFields + " field(s) on " + touchedBeans.size()
                    + " Spring dependent bean(s) to fresh MyBatis JDK proxy for " + mapperType.getName();
            if (!limitations.isEmpty()) {
                return RebindResult.fail(summary + "; limitation: " + join(limitations, ", ")
                        + "; manual restart required for remaining old mapper references");
            }
            if (totalFields == 0) {
                return RebindResult.fail("no existing dependent-bean field holding the old MyBatis proxy for "
                        + mapperType.getName() + " was rebound; manual restart required");
            }
            StringBuilder note = new StringBuilder(summary);
            note.append("; limitation: the original Spring singleton mapper bean and references outside "
                    + "rebound dependent-bean fields (non-Spring objects, uncreated dependents or other "
                    + "unmanaged references) were not replaced; manual restart required if still referenced");
            if (!notices.isEmpty()) note.append(" (").append(join(notices, "; ")).append(")");
            return RebindResult.note(note.toString());
        } catch (Throwable e) {
            return RebindResult.fail("proxy rebind failed for " + mapperType.getName() + ": "
                    + rootMessage(e) + "; manual restart required");
        }
    }

    private static Object createRefreshedProxy(Object originalProxy, Object handler, Class<?> mapperType,
                                               List<Method> newMethods) throws Exception {
        if (!(handler instanceof InvocationHandler)) {
            throw new IllegalStateException("original proxy handler is not an InvocationHandler");
        }
        Class<?>[] interfaces = originalProxy.getClass().getInterfaces();
        if (interfaces == null || interfaces.length == 0) {
            throw new IllegalStateException("original proxy implements no interfaces");
        }
        boolean includesMapper = false;
        for (Class<?> itf : interfaces) {
            if (itf == mapperType) {
                includesMapper = true;
                break;
            }
        }
        if (!includesMapper) {
            Class<?>[] expanded = new Class<?>[interfaces.length + 1];
            expanded[0] = mapperType;
            System.arraycopy(interfaces, 0, expanded, 1, interfaces.length);
            interfaces = expanded;
        }
        ClassLoader parent = mapperType.getClassLoader();
        if (parent == null) parent = originalProxy.getClass().getClassLoader();
        ClassLoader freshLoader = new FreshProxyClassLoader(parent);
        Object proxy = Proxy.newProxyInstance(freshLoader, interfaces, (InvocationHandler) handler);
        if (!mapperType.isInstance(proxy)) {
            throw new IllegalStateException("new proxy does not implement " + mapperType.getName());
        }
        // 不调用 SQL，只校验生成的代理类确实实现了本次新注册的方法（不落到接口抽象方法上）。
        for (Method method : newMethods) {
            Method implementation = proxy.getClass().getMethod(method.getName(), method.getParameterTypes());
            if (Modifier.isAbstract(implementation.getModifiers())
                    || implementation.getDeclaringClass().isInterface()) {
                throw new IllegalStateException("new proxy does not implement " + method.getName());
            }
        }
        return proxy;
    }

    private static int replaceMapperFields(Object target, Object oldHandler, Class<?> mapperType,
                                           Object newProxy, String beanName, List<String> limitations) {
        if (target == null) return 0;
        int changed = 0;
        Class<?> current = target.getClass();
        while (current != null && current != Object.class) {
            Field[] fields;
            try {
                fields = current.getDeclaredFields();
            } catch (Throwable e) {
                limitations.add("cannot read fields of " + current.getName() + " on bean '" + beanName
                        + "': " + rootMessage(e));
                break;
            }
            for (Field field : fields) {
                if (field.isSynthetic()) continue;
                Object value;
                try {
                    field.setAccessible(true);
                    value = field.get(target);
                } catch (Throwable e) {
                    continue;
                }
                if (value == null || value == newProxy) continue;
                if (!mapperType.isInstance(value)) continue;
                if (!Proxy.isProxyClass(value.getClass())) continue;
                Object valueHandler;
                try {
                    valueHandler = Proxy.getInvocationHandler(value);
                } catch (Throwable e) {
                    continue;
                }
                if (valueHandler != oldHandler) continue;

                String fieldName = current.getName() + "." + field.getName();
                int modifiers = field.getModifiers();
                if (Modifier.isStatic(modifiers)) {
                    limitations.add("static field " + fieldName + " on bean '" + beanName
                            + "' still holds old mapper proxy");
                    continue;
                }
                if (Modifier.isFinal(modifiers)) {
                    limitations.add("final field " + fieldName + " on bean '" + beanName
                            + "' still holds old mapper proxy");
                    continue;
                }
                try {
                    field.set(target, newProxy);
                    if (field.get(target) == newProxy) changed++;
                    else {
                        limitations.add("field " + fieldName + " on bean '" + beanName
                                + "' did not accept new mapper proxy");
                    }
                } catch (Throwable e) {
                    limitations.add("cannot replace field " + fieldName + " on bean '" + beanName
                            + "': " + rootMessage(e));
                }
            }
            current = current.getSuperclass();
        }
        return changed;
    }

    private static boolean isDirectMyBatisMapperProxy(Object bean, Class<?> mapperType) {
        if (bean == null || mapperType == null || !mapperType.isInstance(bean)) return false;
        if (!Proxy.isProxyClass(bean.getClass())) return false;
        try {
            Object handler = Proxy.getInvocationHandler(bean);
            return isMyBatisMapperProxy(handler);
        } catch (Throwable e) {
            return false;
        }
    }

    private static boolean isMyBatisMapperProxy(Object handler) {
        if (handler == null) return false;
        Class<?> current = handler.getClass();
        while (current != null) {
            if ("org.apache.ibatis.binding.MapperProxy".equals(current.getName())) return true;
            current = current.getSuperclass();
        }
        return false;
    }

    private static boolean isSpringAdvised(Object bean) {
        if (bean == null) return false;
        Class<?> current = bean.getClass();
        while (current != null) {
            for (Class<?> itf : current.getInterfaces()) {
                if ("org.springframework.aop.framework.Advised".equals(itf.getName())) return true;
            }
            current = current.getSuperclass();
        }
        return false;
    }

    private static Object unwrapStaticSpringTarget(Object bean) {
        Object current = bean;
        Set<Object> seen = Collections.newSetFromMap(new IdentityHashMap<Object, Boolean>());
        while (current != null && seen.add(current)) {
            if (!isSpringAdvised(current)) return current;
            Object targetSource;
            try {
                targetSource = invokeNoArg(current, "getTargetSource");
            } catch (Throwable e) {
                return null;
            }
            if (targetSource == null) return null;
            Object isStatic;
            try {
                isStatic = invokeNoArg(targetSource, "isStatic");
            } catch (Throwable e) {
                return null;
            }
            if (!Boolean.TRUE.equals(isStatic)) return null;
            Object target;
            try {
                target = invokeNoArg(targetSource, "getTarget");
            } catch (Throwable e) {
                return null;
            }
            if (target == null) return null;
            current = target;
        }
        return null;
    }

    private static Object beanFactoryOf(Object context) {
        if (context == null) return null;
        for (String methodName : new String[]{"getBeanFactory", "getAutowireCapableBeanFactory"}) {
            try {
                Method method = findMethod(context.getClass(), methodName);
                if (method == null) continue;
                method.setAccessible(true);
                Object factory = method.invoke(context);
                if (factory != null) return factory;
            } catch (Throwable ignored) {
                // 尝试下一个方法。
            }
        }
        return null;
    }

    private static Object beanNamesForType(Object source, Class<?> type) {
        if (source == null) return null;
        try {
            Method method = findMethod(source.getClass(), "getBeanNamesForType",
                    Class.class, boolean.class, boolean.class);
            if (method != null) {
                method.setAccessible(true);
                return method.invoke(source, type, Boolean.TRUE, Boolean.FALSE);
            }
            method = findMethod(source.getClass(), "getBeanNamesForType", Class.class);
            if (method != null) {
                method.setAccessible(true);
                return method.invoke(source, type);
            }
        } catch (Throwable ignored) {
            // 查询失败按未找到处理。
        }
        return null;
    }

    private static List<String> singletonNames(Object source) {
        List<String> names = new ArrayList<String>();
        if (source == null) return names;
        try {
            Object result = invokeNoArg(source, "getSingletonNames");
            if (result instanceof String[]) {
                for (String name : (String[]) result) {
                    if (name != null && !name.isEmpty()) names.add(name);
                }
            }
        } catch (Throwable ignored) {
            // 非单例注册表或查询失败。
        }
        return names;
    }

    private static Object getSingleton(Object registry, String name) throws Exception {
        if (registry == null) return null;
        Method method = findMethod(registry.getClass(), "getSingleton", String.class);
        if (method == null) return null;
        method.setAccessible(true);
        return method.invoke(registry, name);
    }

    private static boolean isExistingSingleton(Object registry, String name) {
        if (registry == null || name == null) return false;
        try {
            if (getSingleton(registry, name) != null) return true;
        } catch (Throwable ignored) {
            // 继续尝试 & 前缀。
        }
        try {
            return getSingleton(registry, "&" + name) != null;
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static Object existingBeanProduct(Object beanFactory, String beanName) {
        if (!isExistingSingleton(beanFactory, beanName)) return null;
        try {
            return invokeString(beanFactory, "getBean", beanName);
        } catch (Throwable e) {
            return null;
        }
    }

    private static String[] dependentBeans(Object beanFactory, String beanName) {
        if (beanFactory == null || beanName == null) return null;
        try {
            Method method = findMethod(beanFactory.getClass(), "getDependentBeans", String.class);
            if (method == null) return null;
            method.setAccessible(true);
            Object result = method.invoke(beanFactory, beanName);
            return result instanceof String[] ? (String[]) result : null;
        } catch (Throwable e) {
            return null;
        }
    }

    private static Object invokeString(Object target, String methodName, String argument) throws Exception {
        if (target == null) throw new IllegalStateException("null target for " + methodName);
        Method method = findMethod(target.getClass(), methodName, String.class);
        if (method == null) throw new NoSuchMethodException(target.getClass().getName() + "." + methodName);
        method.setAccessible(true);
        try {
            return method.invoke(target, argument);
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause() != null ? e.getCause() : e;
            if (cause instanceof Exception) throw (Exception) cause;
            if (cause instanceof Error) throw (Error) cause;
            throw e;
        }
    }

    private static final class FreshProxyClassLoader extends ClassLoader {
        FreshProxyClassLoader(ClassLoader parent) {
            super(parent);
        }
    }

    private static final class MapperProxyTarget {
        final Object handler;
        final Object originalProxy;
        final List<BeanRef> beanRefs = new ArrayList<BeanRef>();

        MapperProxyTarget(Object handler, Object originalProxy) {
            this.handler = handler;
            this.originalProxy = originalProxy;
        }

        void addBeanRef(Object beanFactory, String beanName) {
            for (BeanRef ref : beanRefs) {
                if (ref.beanFactory == beanFactory && beanName.equals(ref.beanName)) return;
            }
            beanRefs.add(new BeanRef(beanFactory, beanName));
        }
    }

    private static final class BeanRef {
        final Object beanFactory;
        final String beanName;

        BeanRef(Object beanFactory, String beanName) {
            this.beanFactory = beanFactory;
            this.beanName = beanName;
        }
    }

    private static final class RebindResult {
        final String note;
        final String failure;

        private RebindResult(String note, String failure) {
            this.note = note;
            this.failure = failure;
        }

        static RebindResult note(String note) {
            return new RebindResult(note, null);
        }

        static RebindResult fail(String failure) {
            return new RebindResult(null, failure);
        }
    }

    /**
     * 用 MyBatis 原生 MapperAnnotationBuilder 仅解析新增方法：手动设置当前命名空间，
     * 只调用 parseResultMap / parseStatement，不调用 parse()，因此旧 statement 不会被重复注册。
     * 解析失败或未注册成功时删除本次新增的缓存条目，已有映射保持不变。
     */
    private static int parseNewMapperMethods(Object configuration, Class<?> mapperType,
                                             List<Method> methods) throws Exception {
        Class<?> configurationType = configuration.getClass();
        ClassLoader loader = configurationType.getClassLoader();
        Class<?> builderType = Class.forName("org.apache.ibatis.builder.annotation.MapperAnnotationBuilder", false, loader);
        Object builder = builderType.getConstructor(configurationType, Class.class)
                .newInstance(configuration, mapperType);
        Field assistantField = findField(builderType, "assistant");
        if (assistantField == null) throw new IllegalStateException("MapperAnnotationBuilder.assistant not found");
        assistantField.setAccessible(true);
        Object assistant = assistantField.get(builder);
        if (assistant == null) throw new IllegalStateException("MapperAnnotationBuilder.assistant is null");
        Method setNamespace = assistant.getClass().getMethod("setCurrentNamespace", String.class);
        setNamespace.invoke(assistant, mapperType.getName());

        Method parseResultMap = builderType.getDeclaredMethod("parseResultMap", Method.class);
        parseResultMap.setAccessible(true);
        Method parseStatement = builderType.getDeclaredMethod("parseStatement", Method.class);
        parseStatement.setAccessible(true);

        Map<?, ?> mappedStatements = getRequiredMap(configuration, "mappedStatements");
        Map<?, ?> resultMaps = getRequiredMap(configuration, "resultMaps");
        Map<?, ?> parameterMaps = getRequiredMap(configuration, "parameterMaps");
        Map<?, ?> keyGenerators = getRequiredMap(configuration, "keyGenerators");
        Set<?> loadedResources = setField(configuration, "loadedResources");
        Collection<?> incompleteStatements = collectionField(configuration, "incompleteStatements");
        Collection<?> incompleteCacheRefs = collectionField(configuration, "incompleteCacheRefs");
        Collection<?> incompleteResultMaps = collectionField(configuration, "incompleteResultMaps");
        Collection<?> incompleteMethods = collectionField(configuration, "incompleteMethods");

        Set<Object> mappedKeys = new HashSet<Object>(mappedStatements.keySet());
        Set<Object> resultMapKeys = new HashSet<Object>(resultMaps.keySet());
        Set<Object> parameterMapKeys = new HashSet<Object>(parameterMaps.keySet());
        Set<Object> keyGeneratorKeys = new HashSet<Object>(keyGenerators.keySet());
        List<Object> loadedSnapshot = loadedResources == null ? null : new ArrayList<Object>(loadedResources);
        List<Object> incompleteStatementsSnapshot = copyCollection(incompleteStatements);
        List<Object> incompleteCacheRefsSnapshot = copyCollection(incompleteCacheRefs);
        List<Object> incompleteResultMapsSnapshot = copyCollection(incompleteResultMaps);
        List<Object> incompleteMethodsSnapshot = copyCollection(incompleteMethods);

        try {
            for (Method method : methods) {
                String id = mapperType.getName() + "." + method.getName();
                if (mappedStatements.containsKey(id)) continue;
                if ((hasAnnotationNamed(method, "org.apache.ibatis.annotations.Select")
                        || hasAnnotationNamed(method, "org.apache.ibatis.annotations.SelectProvider"))
                        && !hasAnnotationNamed(method, RESULT_MAP_ANNOTATION)) {
                    parseResultMap.invoke(builder, method);
                }
                try {
                    parseStatement.invoke(builder, method);
                } catch (InvocationTargetException e) {
                    Throwable cause = e.getCause() != null ? e.getCause() : e;
                    throw new IllegalStateException("parse method " + method.getName() + " failed: " + rootMessage(cause), cause);
                }
                if (!mappedStatements.containsKey(id)) {
                    throw new IllegalStateException("MyBatis did not register statement " + id);
                }
            }
        } catch (Throwable failure) {
            removeAddedKeys(mappedStatements, mappedKeys);
            removeAddedKeys(resultMaps, resultMapKeys);
            removeAddedKeys(parameterMaps, parameterMapKeys);
            removeAddedKeys(keyGenerators, keyGeneratorKeys);
            restoreSet(loadedResources, loadedSnapshot);
            restoreCollection(incompleteStatements, incompleteStatementsSnapshot);
            restoreCollection(incompleteCacheRefs, incompleteCacheRefsSnapshot);
            restoreCollection(incompleteResultMaps, incompleteResultMapsSnapshot);
            restoreCollection(incompleteMethods, incompleteMethodsSnapshot);
            if (failure instanceof Exception) throw (Exception) failure;
            throw new RuntimeException(failure);
        }

        int added = 0;
        String prefix = mapperType.getName() + ".";
        for (Object key : mappedStatements.keySet()) {
            if (!mappedKeys.contains(key) && key instanceof String && ((String) key).startsWith(prefix)) {
                added++;
            }
        }
        return added;
    }

    private static int clearMapperMethodCache(Map<?, ?> knownMappers, Class<?> mapperType) throws Exception {
        if (knownMappers == null) return 0;
        Object mapperFactory = knownMappers.get(mapperType);
        if (mapperFactory == null) return 0;
        Object cache = null;
        Method getMethodCache = findMethod(mapperFactory.getClass(), "getMethodCache");
        if (getMethodCache != null) {
            getMethodCache.setAccessible(true);
            cache = getMethodCache.invoke(mapperFactory);
        }
        if (cache == null) cache = fieldValue(mapperFactory, "methodCache");
        if (!(cache instanceof Map)) return 0;
        Map<?, ?> raw = (Map<?, ?>) cache;
        int size = raw.size();
        raw.clear();
        return size;
    }

    /**
     * 处理实体类：只清目标类型的 DefaultReflectorFactory.reflectorMap 条目。
     * MyBatis 3.5.17 的自动映射在每次语句执行时由 Reflector 构建，没有跨语句的
     * 实体字段缓存；DefaultResultSetHandler.autoMappingsCache 仅存活于单次查询。
     * 不再为普通类变化遍历全部 mappedStatements / resultMaps。
     */
    private static EntityOutcome refreshEntity(Object configuration, Class<?> type) throws Exception {
        int cleared = 0;
        Object reflectorFactory = invokeNoArg(configuration, "getReflectorFactory");
        if (reflectorFactory != null) {
            Field reflectorMapField = findField(reflectorFactory.getClass(), "reflectorMap");
            if (reflectorMapField != null) {
                reflectorMapField.setAccessible(true);
                Object rawMap = reflectorMapField.get(reflectorFactory);
                if (rawMap instanceof Map) {
                    Map<?, ?> reflectorMap = (Map<?, ?>) rawMap;
                    if (reflectorMap.containsKey(type)) {
                        reflectorMap.remove(type);
                        cleared++;
                    }
                }
            }
        }

        if (isMyBatisPlusEntityCached(type)) {
            return EntityOutcome.fail("MyBatis-Plus TableInfo cache contains " + type.getName()
                    + ": generated CRUD/TableInfo cannot be refreshed by MyBatis core"
                    + (cleared > 0 ? " (core reflector cache cleared)" : "")
                    + "; manual restart required");
        }
        if (cleared == 0) return EntityOutcome.irrelevant();
        String message = "cleared MyBatis reflector cache for " + type.getName();
        return EntityOutcome.success(message);
    }

    private static boolean typeEquals(Object target, Class<?> type) {
        if (target == null) return false;
        try {
            Method getType = findMethod(target.getClass(), "getType");
            if (getType != null) return getType.invoke(target) == type;
        } catch (Throwable ignored) {
            // ignore
        }
        return false;
    }

    private static boolean extendsMyBatisPlusBaseMapper(Class<?> type) {
        Set<Class<?>> visited = new HashSet<Class<?>>();
        List<Class<?>> queue = new ArrayList<Class<?>>();
        for (Class<?> itf : type.getInterfaces()) queue.add(itf);
        while (!queue.isEmpty()) {
            Class<?> current = queue.remove(0);
            if (current == null || !visited.add(current)) continue;
            String name = current.getName();
            for (String base : MP_BASE_MAPPERS) {
                if (base.equals(name)) return true;
            }
            for (Class<?> parent : current.getInterfaces()) queue.add(parent);
        }
        return false;
    }

    /** 只读已加载的 MyBatis-Plus 缓存判断目标实体是否由 MP 管理；未加载时视为与 MP 无关。 */
    private static boolean isMyBatisPlusEntityCached(Class<?> type) {
        ClassLoader loader = type.getClassLoader();
        if (loader == null) return false;
        try {
            Class<?> helper = Class.forName("com.baomidou.mybatisplus.core.metadata.TableInfoHelper", false, loader);
            Field cacheField = findField(helper, "TABLE_INFO_CACHE");
            if (cacheField == null) return false;
            cacheField.setAccessible(true);
            Object raw = cacheField.get(null);
            if (!(raw instanceof Map)) return false;
            Map<?, ?> cache = (Map<?, ?>) raw;
            if (cache.containsKey(type)) return true;
            for (Object value : cache.values()) {
                if (value != null && typeEquals(value, type)) return true;
            }
        } catch (Throwable ignored) {
            // MyBatis-Plus 不在 classpath 或内部结构不同，按非 MP 实体处理。
        }
        return false;
    }

    private static boolean hasStatementAnnotation(Method method) {
        for (String name : STATEMENT_ANNOTATIONS) {
            if (hasAnnotationNamed(method, name)) return true;
        }
        return false;
    }

    private static boolean hasAnnotationNamed(Method method, String annotationName) {
        try {
            for (Annotation annotation : method.getAnnotations()) {
                if (annotationName.equals(annotation.annotationType().getName())) return true;
            }
        } catch (Throwable ignored) {
            // 注解读取失败按无注解处理。
        }
        return false;
    }

    private static Object invokeNoArg(Object target, String methodName) throws Exception {
        Method method = findMethod(target.getClass(), methodName);
        if (method == null) throw new NoSuchMethodException(target.getClass().getName() + "." + methodName + "()");
        method.setAccessible(true);
        try {
            return method.invoke(target);
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause() != null ? e.getCause() : e;
            throw new Exception(rootMessage(cause), cause);
        }
    }

    private static Method findMethod(Class<?> type, String name, Class<?>... parameterTypes) {
        Class<?> current = type;
        while (current != null) {
            try {
                return current.getMethod(name, parameterTypes);
            } catch (NoSuchMethodException ignored) {
                current = current.getSuperclass();
            }
        }
        // 非公开方法（例如包内可见的 MapperAnnotationBuilder.parseStatement）也允许查找。
        current = type;
        while (current != null) {
            try {
                Method method = current.getDeclaredMethod(name, parameterTypes);
                method.setAccessible(true);
                return method;
            } catch (NoSuchMethodException ignored) {
                current = current.getSuperclass();
            } catch (Throwable ignored) {
                current = current.getSuperclass();
            }
        }
        return null;
    }

    private static Field findField(Class<?> type, String name) {
        Class<?> current = type;
        while (current != null) {
            try {
                Field field = current.getDeclaredField(name);
                field.setAccessible(true);
                return field;
            } catch (NoSuchFieldException ignored) {
                current = current.getSuperclass();
            } catch (Throwable ignored) {
                current = current.getSuperclass();
            }
        }
        return null;
    }

    private static Object fieldValue(Object target, String... path) {
        if (target == null) return null;
        Object current = target;
        for (String name : path) {
            if (current == null) return null;
            Field field = findField(current.getClass(), name);
            if (field == null) return null;
            try {
                current = field.get(current);
            } catch (Throwable ignored) {
                return null;
            }
        }
        return current;
    }

    private static Map<?, ?> mapField(Object target, String name) {
        Object value = fieldValue(target, name);
        return value instanceof Map ? (Map<?, ?>) value : null;
    }

    private static Map<?, ?> getRequiredMap(Object target, String name) throws Exception {
        Map<?, ?> map = mapField(target, name);
        if (map == null) throw new IllegalStateException("MyBatis Configuration field not found: " + name);
        return map;
    }

    private static Map<?, ?> castMap(Object value) {
        return value instanceof Map ? (Map<?, ?>) value : null;
    }

    private static Set<?> setField(Object target, String name) {
        Object value = fieldValue(target, name);
        return value instanceof Set ? (Set<?>) value : null;
    }

    private static Collection<?> collectionField(Object target, String name) {
        Object value = fieldValue(target, name);
        return value instanceof Collection ? (Collection<?>) value : null;
    }

    private static void removeAddedKeys(Map<?, ?> map, Set<Object> snapshotKeys) {
        if (map == null) return;
        @SuppressWarnings("unchecked")
        Map<Object, Object> raw = (Map<Object, Object>) map;
        List<Object> keys = new ArrayList<Object>(raw.keySet());
        for (Object key : keys) {
            if (!snapshotKeys.contains(key)) raw.remove(key);
        }
    }

    private static void restoreSet(Set<?> set, List<Object> snapshot) {
        if (set == null || snapshot == null) return;
        @SuppressWarnings("unchecked")
        Set<Object> raw = (Set<Object>) set;
        raw.clear();
        raw.addAll(snapshot);
    }

    private static void restoreCollection(Collection<?> collection, List<Object> snapshot) {
        if (collection == null || snapshot == null) return;
        @SuppressWarnings("unchecked")
        Collection<Object> raw = (Collection<Object>) collection;
        raw.clear();
        raw.addAll(snapshot);
    }

    private static List<Object> copyCollection(Collection<?> collection) {
        if (collection == null) return null;
        return new ArrayList<Object>(collection);
    }

    private static String rootMessage(Throwable e) {
        Throwable current = e;
        while (current.getCause() != null && current.getCause() != current) {
            current = current.getCause();
        }
        String message = current.getMessage();
        if (message == null || message.trim().isEmpty()) return current.getClass().getSimpleName();
        return current.getClass().getSimpleName() + ": " + message;
    }

    private static String join(List<String> values, String delimiter) {
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < values.size(); i++) {
            if (i > 0) sb.append(delimiter);
            sb.append(values.get(i));
        }
        return sb.toString();
    }

    private static final class MapperOutcome {
        final boolean relevant;
        final String message;
        final String failure;

        private MapperOutcome(boolean relevant, String message, String failure) {
            this.relevant = relevant;
            this.message = message;
            this.failure = failure;
        }

        static MapperOutcome irrelevant() {
            return new MapperOutcome(false, null, null);
        }

        static MapperOutcome success(String message) {
            return new MapperOutcome(true, message, null);
        }

        static MapperOutcome fail(String failure) {
            return new MapperOutcome(true, null, failure);
        }
    }

    private static final class EntityOutcome {
        final boolean relevant;
        final String message;
        final String failure;

        private EntityOutcome(boolean relevant, String message, String failure) {
            this.relevant = relevant;
            this.message = message;
            this.failure = failure;
        }

        static EntityOutcome irrelevant() {
            return new EntityOutcome(false, null, null);
        }

        static EntityOutcome success(String message) {
            return new EntityOutcome(true, message, null);
        }

        static EntityOutcome fail(String failure) {
            return new EntityOutcome(true, null, failure);
        }
    }
}
