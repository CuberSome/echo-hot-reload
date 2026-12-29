package dev.echo.agent;

import java.lang.annotation.Annotation;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.net.URI;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Set;

/**
 * Spring 结构变更的轻量热处理（纯反射、零新依赖）：
 * - register：新增未加载的 @Component 类，在唯一匹配的活动上下文中按 Spring 生命周期注册；
 * - inject：类重定义后，只为已有单例/安全的静态代理目标补齐新出现的空 @Autowired 字段。
 */
final class SpringChanges {
    private static final String COMPONENT = "org.springframework.stereotype.Component";
    private static final String SERVICE = "org.springframework.stereotype.Service";
    private static final String REPOSITORY = "org.springframework.stereotype.Repository";
    private static final String CONTROLLER = "org.springframework.stereotype.Controller";
    private static final String REST_CONTROLLER = "org.springframework.web.bind.annotation.RestController";
    private static final String VALUE = "org.springframework.beans.factory.annotation.Value";
    private static final String CONFIGURATION = "org.springframework.context.annotation.Configuration";
    private static final String BEAN = "org.springframework.context.annotation.Bean";
    private static final String GENERIC_BEAN_DEFINITION =
            "org.springframework.beans.factory.support.GenericBeanDefinition";

    private static final String BEAN_DEFINITION_REGISTRY =
            "org.springframework.beans.factory.support.BeanDefinitionRegistry";
    private static final String BEAN_DEFINITION =
            "org.springframework.beans.factory.config.BeanDefinition";
    private static final String ANNOTATED_GENERIC_BEAN_DEFINITION =
            "org.springframework.beans.factory.annotation.AnnotatedGenericBeanDefinition";
    private static final String ANNOTATION_CONFIG_UTILS =
            "org.springframework.context.annotation.AnnotationConfigUtils";
    private static final String BEAN_NAME_GENERATOR =
            "org.springframework.context.annotation.AnnotationBeanNameGenerator";
    private static final String DEPENDENCY_DESCRIPTOR =
            "org.springframework.beans.factory.config.DependencyDescriptor";
    private static final String ADVISED =
            "org.springframework.aop.framework.Advised";

    private SpringChanges() {}

    /**
     * 新增类热注册。返回 "" 表示与 Spring 无关/明确跳过，"OK:" 表示成功，"ERR:" 表示失败或需手动重启。
     */
    static String register(String name, List<Object> contexts, Path root) {
        if (name == null || name.trim().isEmpty()) return "";
        String className = normalizeClassName(name);
        if (className.isEmpty() || contexts == null || contexts.isEmpty()) return "";

        String newPackage = packageOfClass(className);
        try {
            Class<?> type = loadClass(className, contexts);
            if (type == null) return "";

            Annotation stereotype = directStereotype(type);
            if (stereotype == null) return "";
            if (shouldSkip(type)) return "";

            boolean controller = isControllerAnnotation(stereotype);

            // 唯一匹配活动上下文：上下文中已有应用组件位于新增类的同包或其父包。
            List<Object> matching = new ArrayList<>();
            Set<Object> seenContexts = Collections.newSetFromMap(new IdentityHashMap<Object, Boolean>());
            for (Object ctx : contexts) {
                if (ctx == null || !seenContexts.add(ctx)) continue;
                if (!isContextActive(ctx)) continue;
                if (contextHasApplicationComponent(ctx, newPackage)) matching.add(ctx);
            }
            if (matching.isEmpty()) {
                return "ERR:no matching active Spring context for " + className + "; manual restart required";
            }
            if (matching.size() > 1) {
                return "ERR:ambiguous Spring context for " + className + "; manual restart required";
            }

            Object context = matching.get(0);
            ClassLoader loader = loaderOf(context);
            Class<?> targetType;
            try {
                targetType = Class.forName(className, false, loader);
            } catch (ClassNotFoundException e) {
                return "ERR:context cannot load " + className + "; manual restart required";
            } catch (LinkageError e) {
                return "ERR:cannot load " + className + ": " + describe(e);
            }
            stereotype = directStereotype(targetType);
            if (stereotype == null) return "";
            if (shouldSkip(targetType)) return "";
            controller = isControllerAnnotation(stereotype);

            if (!codeSourceMatches(targetType, root)) {
                return "ERR:CodeSource mismatch for " + className + " (root=" + root + "); manual restart required";
            }

            Object beanFactory = beanFactoryOf(context);
            Object registry = registryOf(context, beanFactory, loader);
            if (registry == null) {
                return "ERR:context is not a BeanDefinitionRegistry for " + className + "; manual restart required";
            }

            Object beanDefinition = createBeanDefinition(targetType, loader);
            String beanName = generateBeanName(
                    targetType, className, stereotype, beanDefinition, registry, beanFactory, loader);
            if (beanName == null || beanName.isEmpty()) {
                return "ERR:cannot determine bean name for " + className;
            }
            if (nameInUse(registry, beanFactory != null ? beanFactory : context, beanName, targetType)) {
                return "ERR:bean name or type already exists for " + className + " as " + beanName
                        + "; manual restart required";
            }

            boolean registered = false;
            try {
                Class<?> registryType = Class.forName(BEAN_DEFINITION_REGISTRY, false, loader);
                Class<?> definitionType = Class.forName(BEAN_DEFINITION, false, loader);
                if (!registryType.isInstance(registry)) {
                    throw new IllegalStateException("context does not implement BeanDefinitionRegistry");
                }
                Method registerMethod = registryType.getMethod(
                        "registerBeanDefinition", String.class, definitionType);
                registerMethod.setAccessible(true);
                registerMethod.invoke(registry, beanName, beanDefinition);
                registered = true;

                Object source = beanFactory != null ? beanFactory : context;
                invoke(source, "getBean", beanName);

                if (controller) {
                    int routes = SpringRefresher.FrameworkCacheRefresher.refreshControllerMappings(contexts, targetType);
                    if (routes <= 0) {
                        throw new IllegalStateException("controller route refresh failed (status=" + routes + ")");
                    }
                }
                return "OK:registered " + className + " as " + beanName
                        + (controller ? " (controller routes refreshed)" : "");
            } catch (Throwable e) {
                List<String> rollbackErrors = registered
                        ? rollback(registry, beanFactory, beanName)
                        : Collections.<String>emptyList();
                StringBuilder message = new StringBuilder("ERR:register failed for ")
                        .append(className).append(" as ").append(beanName).append(": ").append(describe(e));
                if (!rollbackErrors.isEmpty()) {
                    message.append("; rollback failed: ").append(join(rollbackErrors))
                            .append("; manual restart required");
                } else if (controller && registered) {
                    message.append("; controller registration rolled back; manual restart may be required");
                }
                return message.toString();
            }
        } catch (Throwable e) {
            return "ERR:register failed for " + className + ": " + describe(e);
        }
    }

    /**
     * 类重定义后的字段补注入。返回 "" 表示无相关目标/无需处理，"OK:" 表示成功，"ERR:" 表示失败。
     */
    static String inject(Class<?> type, List<Object> contexts) {
        if (type == null || contexts == null || contexts.isEmpty()) return "";

        // 先筛选可注入的实例 @Autowired / @Value 字段，无候选时不扫描任何上下文。
        List<Field> fields = new ArrayList<>();
        List<Annotation> annotations = new ArrayList<>();
        List<Boolean> valueFlags = new ArrayList<>();
        for (Field field : type.getDeclaredFields()) {
            int modifiers = field.getModifiers();
            if (Modifier.isStatic(modifiers) || Modifier.isFinal(modifiers)) continue;
            Annotation autowired = findAutowired(field);
            if (autowired != null) {
                fields.add(field);
                annotations.add(autowired);
                valueFlags.add(Boolean.FALSE);
                continue;
            }
            Annotation valueAnn = findValue(field);
            if (valueAnn != null) {
                fields.add(field);
                annotations.add(valueAnn);
                valueFlags.add(Boolean.TRUE);
            }
        }
        if (fields.isEmpty()) return "";

        List<String> errors = new ArrayList<>();
        Set<Object> scannedTargets = Collections.newSetFromMap(new IdentityHashMap<Object, Boolean>());
        Set<Object> injectedTargets = Collections.newSetFromMap(new IdentityHashMap<Object, Boolean>());
        int injectedFields = 0;

        for (Object ctx : contexts) {
            if (ctx == null) continue;
            if (!isContextActive(ctx)) continue;
            try {
                Object beanFactory = beanFactoryOf(ctx);
                Object source = beanFactory != null ? beanFactory : ctx;
                ClassLoader loader = loaderOf(source);
                Object namesObj;
                try {
                    // 按类型查询且不允许提前初始化，避免全局单例名扫描和懒加载触发。
                    namesObj = invoke(source, "getBeanNamesForType",
                            type, Boolean.TRUE, Boolean.FALSE);
                } catch (Throwable e) {
                    continue;
                }
                if (!(namesObj instanceof String[])) continue;

                for (String beanName : (String[]) namesObj) {
                    Object bean;
                    try {
                        bean = invoke(source, "getSingleton", beanName);
                    } catch (Throwable e) {
                        continue;
                    }
                    if (bean == null) continue;

                    Object target = safeInjectTarget(bean, loader);
                    if (target == null) continue;
                    if (!type.isInstance(target)) continue;
                    if (!scannedTargets.add(target)) continue;

                    for (int i = 0; i < fields.size(); i++) {
                        Field field = fields.get(i);
                        Annotation annotation = annotations.get(i);
                        boolean isValue = valueFlags.get(i).booleanValue();
                        try {
                            field.setAccessible(true);
                            Object current = field.get(target);
                            // @Autowired 保留已有非空值；@Value 允许重绑变更后的表达式/默认值。
                            if (!isValue && current != null) continue;
                            boolean required = !isValue && autowiredRequired(annotation);
                            Object value = resolveDependency(source, field, isValue || required, beanName, loader);
                            if (value == null) {
                                if (required || isValue) {
                                    errors.add(beanName + "." + field.getName() + ": resolved null");
                                }
                                continue;
                            }
                            if (isValue && java.util.Objects.equals(current, value)) continue;
                            field.set(target, value);
                            injectedFields++;
                            injectedTargets.add(target);
                        } catch (Throwable e) {
                            errors.add(beanName + "." + field.getName() + ": " + describe(e));
                        }
                    }
                }
            } catch (Throwable e) {
                errors.add("context scan: " + describe(e));
            }
        }

        if (!errors.isEmpty()) {
            StringBuilder message = new StringBuilder("ERR:inject failed for ")
                    .append(type.getName()).append(": ").append(join(errors));
            if (injectedFields > 0) {
                message.append(" (").append(injectedFields).append(" field(s) injected)");
            }
            return message.toString();
        }
        if (injectedFields == 0) return "";
        return "OK:injected " + injectedFields + " field(s) on " + injectedTargets.size()
                + " bean(s) for " + type.getName();
    }

    /**
     * 对已加载的 @Configuration 类新增的 @Bean 方法执行增量注册（跳过已存在同名 Bean）。
     */
    static String refreshConfigurationBeans(Class<?> type, List<Object> contexts) {
        if (type == null || contexts == null || contexts.isEmpty()) return "";
        int modifiers = type.getModifiers();
        if (Modifier.isAbstract(modifiers) || Modifier.isInterface(modifiers)) return "";
        if (!hasAnnotation(type, CONFIGURATION)) return "";

        List<Method> beanMethods = new ArrayList<>();
        for (Method method : type.getDeclaredMethods()) {
            int m = method.getModifiers();
            if (Modifier.isAbstract(m) || Modifier.isPrivate(m)) continue;
            Annotation beanAnn = findAnnotationByName(method.getDeclaredAnnotations(), BEAN);
            if (beanAnn != null) beanMethods.add(method);
        }
        if (beanMethods.isEmpty()) return "";

        List<String> registered = new ArrayList<>();
        List<String> errors = new ArrayList<>();
        for (Object ctx : contexts) {
            if (ctx == null || !isContextActive(ctx)) continue;
            Object beanFactory = beanFactoryOf(ctx);
            ClassLoader loader = beanFactory != null ? loaderOf(beanFactory) : loaderOf(ctx);
            Object registry = registryOf(ctx, beanFactory, loader);
            if (beanFactory == null || registry == null) continue;
            try {
                Object namesObj = invoke(beanFactory, "getBeanNamesForType", type, Boolean.TRUE, Boolean.FALSE);
                if (!(namesObj instanceof String[])) continue;
                String configBeanName = null;
                for (String name : (String[]) namesObj) {
                    if (name == null || name.isEmpty()) continue;
                    try {
                        if (invoke(beanFactory, "getSingleton", name) != null) {
                            configBeanName = name;
                            break;
                        }
                    } catch (Throwable ignored) {}
                }
                if (configBeanName == null) continue;

                try {
                    Class<?> reflectionUtils = Class.forName("org.springframework.util.ReflectionUtils", false, loader);
                    reflectionUtils.getMethod("clearCache").invoke(null);
                } catch (Throwable ignored) {}
                try {
                    Class<?> annotationUtils = Class.forName("org.springframework.core.annotation.AnnotationUtils", false, loader);
                    annotationUtils.getMethod("clearCache").invoke(null);
                } catch (Throwable ignored) {}

                for (Method method : beanMethods) {
                    Annotation beanAnn = findAnnotationByName(method.getDeclaredAnnotations(), BEAN);
                    String newBeanName = resolveBeanMethodName(beanAnn, method);
                    if (nameInUse(registry, beanFactory, newBeanName, method.getReturnType())) continue;

                    boolean isRegistered = false;
                    try {
                        Class<?> defType = Class.forName(GENERIC_BEAN_DEFINITION, false, loader);
                        Object definition = defType.getConstructor().newInstance();
                        if (!Modifier.isStatic(method.getModifiers())) {
                            invoke(definition, "setFactoryBeanName", configBeanName);
                        } else {
                            invoke(definition, "setBeanClass", type);
                        }
                        invoke(definition, "setFactoryMethodName", method.getName());
                        invoke(registry, "registerBeanDefinition", newBeanName, definition);
                        isRegistered = true;
                        invoke(beanFactory, "getBean", newBeanName);
                        registered.add(newBeanName);
                    } catch (Throwable e) {
                        if (isRegistered) rollback(registry, beanFactory, newBeanName);
                        errors.add(newBeanName + ": " + describe(e));
                    }
                }
            } catch (Throwable e) {
                errors.add("context scan: " + describe(e));
            }
        }

        if (!errors.isEmpty()) {
            String suffix = registered.isEmpty() ? "" : " (registered: " + join(registered) + ")";
            return "ERR:@Bean refresh failed for " + type.getName() + ": " + join(errors) + suffix;
        }
        if (registered.isEmpty()) return "";
        return "OK:registered " + registered.size() + " @Bean(s): " + join(registered);
    }

    private static boolean hasAnnotation(Class<?> type, String annotationName) {
        return findAnnotationByName(type.getDeclaredAnnotations(), annotationName) != null;
    }

    private static Annotation findAnnotationByName(Annotation[] annotations, String targetName) {
        for (Annotation ann : annotations) {
            if (targetName.equals(ann.annotationType().getName())) return ann;
        }
        return null;
    }

    private static String resolveBeanMethodName(Annotation beanAnn, Method method) {
        for (String attr : new String[]{"name", "value"}) {
            try {
                Object raw = beanAnn.annotationType().getMethod(attr).invoke(beanAnn);
                if (raw instanceof String[]) {
                    String[] arr = (String[]) raw;
                    if (arr.length > 0 && arr[0] != null && !arr[0].trim().isEmpty()) {
                        return arr[0].trim();
                    }
                }
            } catch (Throwable ignored) {}
        }
        return method.getName();
    }

    private static String normalizeClassName(String name) {
        String className = name.trim();
        if (className.endsWith(".class")) className = className.substring(0, className.length() - 6);
        className = className.replace('/', '.').replace('\\', '.');
        while (className.startsWith(".")) className = className.substring(1);
        return className;
    }

    private static String packageOfClass(String className) {
        int idx = className.lastIndexOf('.');
        return idx < 0 ? "" : className.substring(0, idx);
    }

    private static boolean packageMatches(String newPackage, String existingPackage) {
        if (newPackage == null || existingPackage == null) return false;
        if (newPackage.equals(existingPackage)) return true;
        if (existingPackage.isEmpty()) return false;
        return newPackage.startsWith(existingPackage + ".");
    }

    private static ClassLoader loaderOf(Object object) {
        ClassLoader loader = null;
        if (object != null) loader = object.getClass().getClassLoader();
        if (loader == null) loader = Thread.currentThread().getContextClassLoader();
        if (loader == null) loader = SpringChanges.class.getClassLoader();
        return loader;
    }

    private static Class<?> loadClass(String className, List<Object> contexts) throws LinkageError {
        Set<ClassLoader> loaders = Collections.newSetFromMap(new IdentityHashMap<ClassLoader, Boolean>());
        for (Object ctx : contexts) {
            if (ctx == null) continue;
            loaders.add(loaderOf(ctx));
        }
        loaders.add(loaderOf(null));
        loaders.add(SpringChanges.class.getClassLoader());
        for (ClassLoader loader : loaders) {
            try {
                return Class.forName(className, false, loader);
            } catch (ClassNotFoundException ignored) {
                // 尝试下一个上下文类加载器。
            }
        }
        return null;
    }

    private static Annotation directStereotype(Class<?> type) {
        try {
            for (Annotation annotation : type.getDeclaredAnnotations()) {
                String annotationName = annotation.annotationType().getName();
                if (COMPONENT.equals(annotationName) || SERVICE.equals(annotationName)
                        || REPOSITORY.equals(annotationName) || CONTROLLER.equals(annotationName)
                        || REST_CONTROLLER.equals(annotationName)) {
                    return annotation;
                }
            }
        } catch (Throwable ignored) {}
        return null;
    }

    private static boolean isControllerAnnotation(Annotation stereotype) {
        if (stereotype == null) return false;
        String name = stereotype.annotationType().getName();
        return CONTROLLER.equals(name) || REST_CONTROLLER.equals(name);
    }

    private static boolean shouldSkip(Class<?> type) {
        int modifiers = type.getModifiers();
        if (Modifier.isAbstract(modifiers) || Modifier.isInterface(modifiers)
                || type.isMemberClass() || type.getEnclosingClass() != null) {
            return true;
        }
        try {
            for (Annotation annotation : type.getDeclaredAnnotations()) {
                if (isConditionalOrConfig(annotation.annotationType(), new HashSet<Class<?>>())) return true;
            }
        } catch (Throwable ignored) {}
        return false;
    }

    private static boolean isConditionalOrConfig(Class<?> annotationType, Set<Class<?>> seen) {
        String name = annotationType.getName();
        String simpleName = annotationType.getSimpleName();
        if ("org.springframework.context.annotation.Configuration".equals(name)
                || "org.springframework.context.annotation.Conditional".equals(name)
                || "org.springframework.context.annotation.Profile".equals(name)
                || name.startsWith("org.springframework.boot.autoconfigure.condition.Conditional")
                || simpleName.startsWith("Conditional")) {
            return true;
        }
        if (!seen.add(annotationType)) return false;
        try {
            for (Annotation meta : annotationType.getDeclaredAnnotations()) {
                if (isConditionalOrConfig(meta.annotationType(), seen)) return true;
            }
        } catch (Throwable ignored) {}
        return false;
    }

    private static boolean codeSourceMatches(Class<?> type, Path root) {
        if (root == null) return false;
        try {
            java.security.ProtectionDomain domain = type.getProtectionDomain();
            java.security.CodeSource codeSource = domain == null ? null : domain.getCodeSource();
            if (codeSource == null || codeSource.getLocation() == null) return false;
            URI location = codeSource.getLocation().toURI();
            Path actual = Paths.get(location).toAbsolutePath().normalize();
            Path expected = root.toAbsolutePath().normalize();
            if (actual.equals(expected)) return true;
            try {
                if (Files.exists(actual) && Files.exists(expected) && Files.isSameFile(actual, expected)) {
                    return true;
                }
            } catch (Throwable ignored) {}
            return false;
        } catch (Throwable e) {
            return false;
        }
    }

    private static boolean isContextActive(Object context) {
        try {
            Method isActive = findCompatibleMethod(context.getClass(), "isActive", new Object[0]);
            if (isActive != null) {
                isActive.setAccessible(true);
                Object active = isActive.invoke(context);
                if (active instanceof Boolean && !((Boolean) active).booleanValue()) return false;
            }
        } catch (Throwable ignored) {}
        return true;
    }

    private static Object beanFactoryOf(Object context) {
        for (String methodName : new String[]{"getBeanFactory", "getAutowireCapableBeanFactory"}) {
            try {
                Method method = findCompatibleMethod(context.getClass(), methodName, new Object[0]);
                if (method == null) continue;
                method.setAccessible(true);
                Object factory = method.invoke(context);
                if (factory != null) return factory;
            } catch (Throwable ignored) {}
        }
        return null;
    }

    private static Object registryOf(Object context, Object beanFactory, ClassLoader loader) {
        try {
            Class<?> registryType = Class.forName(BEAN_DEFINITION_REGISTRY, false, loader);
            if (beanFactory != null && registryType.isInstance(beanFactory)) return beanFactory;
            if (registryType.isInstance(context)) return context;
        } catch (Throwable ignored) {}
        return null;
    }

    private static boolean contextHasApplicationComponent(Object context, String newPackage) {
        ClassLoader loader = loaderOf(context);
        try {
            Object beanFactory = beanFactoryOf(context);
            Object registry = registryOf(context, beanFactory, loader);
            if (registry != null) {
                Object namesObj = invoke(registry, "getBeanDefinitionNames");
                if (namesObj instanceof String[]) {
                    for (String beanName : (String[]) namesObj) {
                        Object definition;
                        try {
                            definition = invoke(registry, "getBeanDefinition", beanName);
                        } catch (Throwable e) {
                            continue;
                        }
                        String beanClassName = beanClassName(definition);
                        if (beanClassName != null
                                && packageMatches(newPackage, packageOfClass(beanClassName))) {
                            return true;
                        }
                    }
                }
            }
            Object source = beanFactory != null ? beanFactory : context;
            try {
                Object singletonNames = invoke(source, "getSingletonNames");
                if (singletonNames instanceof String[]) {
                    for (String singletonName : (String[]) singletonNames) {
                        Object singleton;
                        try {
                            singleton = invoke(source, "getSingleton", singletonName);
                        } catch (Throwable e) {
                            continue;
                        }
                        if (singleton != null
                                && packageMatches(newPackage, packageOfClass(singleton.getClass().getName()))) {
                            return true;
                        }
                    }
                }
            } catch (Throwable ignored) {}
        } catch (Throwable ignored) {}
        return false;
    }

    private static String beanClassName(Object definition) {
        if (definition == null) return null;
        try {
            Object className = invoke(definition, "getBeanClassName");
            if (className instanceof String && !((String) className).isEmpty()) return (String) className;
        } catch (Throwable ignored) {}
        try {
            Object metadata = invoke(definition, "getMetadata");
            if (metadata != null) {
                Object className = invoke(metadata, "getClassName");
                if (className instanceof String && !((String) className).isEmpty()) return (String) className;
            }
        } catch (Throwable ignored) {}
        return null;
    }

    private static Object createBeanDefinition(Class<?> type, ClassLoader loader) throws Exception {
        Class<?> definitionType = Class.forName(ANNOTATED_GENERIC_BEAN_DEFINITION, false, loader);
        Constructor<?> constructor = definitionType.getConstructor(Class.class);
        constructor.setAccessible(true);
        Object definition = constructor.newInstance(type);
        try {
            Class<?> utilsType = Class.forName(ANNOTATION_CONFIG_UTILS, false, loader);
            Method process = findCompatibleMethod(
                    utilsType, "processCommonDefinitionAnnotations", new Object[]{definition});
            if (process != null) {
                process.setAccessible(true);
                process.invoke(null, definition);
            }
        } catch (Throwable ignored) {
            // 旧版 Spring 不存在该方法时仍按基本组件定义注册。
        }
        return definition;
    }

    private static String generateBeanName(Class<?> type, String className, Annotation stereotype,
                                           Object beanDefinition, Object registry, Object beanFactory,
                                           ClassLoader loader) {
        try {
            Class<?> generatorType = Class.forName(BEAN_NAME_GENERATOR, false, loader);
            Constructor<?> constructor = generatorType.getDeclaredConstructor();
            constructor.setAccessible(true);
            Object generator = constructor.newInstance();
            Object generated = invoke(generator, "generateBeanName", beanDefinition, registry);
            if (generated instanceof String && !((String) generated).isEmpty()) {
                return (String) generated;
            }
        } catch (Throwable ignored) {}

        String shortName = type.getSimpleName();
        if (shortName.isEmpty()) {
            int idx = className.lastIndexOf('.');
            shortName = idx < 0 ? className : className.substring(idx + 1);
        }
        try {
            if (stereotype != null) {
                Method valueMethod = stereotype.annotationType().getMethod("value");
                Object value = valueMethod.invoke(stereotype);
                if (value instanceof String && !((String) value).trim().isEmpty()) {
                    return ((String) value).trim();
                }
            }
        } catch (Throwable ignored) {}
        return java.beans.Introspector.decapitalize(shortName);
    }

    private static boolean nameInUse(Object registry, Object contextOrFactory, String beanName, Class<?> type) {
        try {
            Object contains = invoke(registry, "containsBeanDefinition", beanName);
            if (Boolean.TRUE.equals(contains)) return true;
        } catch (Throwable ignored) {}
        try {
            Object inUse = invoke(registry, "isBeanNameInUse", beanName);
            if (Boolean.TRUE.equals(inUse)) return true;
        } catch (Throwable ignored) {}
        if (contextOrFactory != null) {
            try {
                Object names;
                try {
                    names = invoke(contextOrFactory, "getBeanNamesForType",
                            type, Boolean.TRUE, Boolean.FALSE);
                } catch (Throwable e) {
                    names = invoke(contextOrFactory, "getBeanNamesForType", type);
                }
                if (names instanceof String[] && ((String[]) names).length > 0) return true;
                if (names instanceof Collection && !((Collection<?>) names).isEmpty()) return true;
                if (names instanceof Object[] && ((Object[]) names).length > 0) return true;
            } catch (Throwable ignored) {}
        }
        return false;
    }

    private static List<String> rollback(Object registry, Object beanFactory, String beanName) {
        List<String> errors = new ArrayList<>();
        if (beanFactory != null) {
            try {
                invoke(beanFactory, "destroySingleton", beanName);
            } catch (NoSuchMethodException ignored) {
                // 非标准 BeanFactory 可能没有该方法；仍继续移除 BeanDefinition。
            } catch (Throwable e) {
                errors.add("destroySingleton: " + describe(e));
            }
        }
        try {
            invoke(registry, "removeBeanDefinition", beanName);
        } catch (Throwable e) {
            errors.add("removeBeanDefinition: " + describe(e));
        }
        return errors;
    }

    private static Annotation findAutowired(Field field) {
        try {
            for (Annotation annotation : field.getDeclaredAnnotations()) {
                if (isAutowiredAnnotation(annotation.annotationType(), new HashSet<Class<?>>())) {
                    return annotation;
                }
            }
        } catch (Throwable ignored) {}
        return null;
    }

    private static Annotation findValue(Field field) {
        try {
            return findAnnotationByName(field.getDeclaredAnnotations(), VALUE);
        } catch (Throwable ignored) {}
        return null;
    }

    private static boolean isAutowiredAnnotation(Class<?> annotationType, Set<Class<?>> seen) {
        if ("org.springframework.beans.factory.annotation.Autowired".equals(annotationType.getName())) {
            return true;
        }
        if (!seen.add(annotationType)) return false;
        try {
            for (Annotation meta : annotationType.getDeclaredAnnotations()) {
                if (isAutowiredAnnotation(meta.annotationType(), seen)) return true;
            }
        } catch (Throwable ignored) {}
        return false;
    }

    private static boolean autowiredRequired(Annotation autowired) {
        try {
            Method required = autowired.annotationType().getMethod("required");
            Object value = required.invoke(autowired);
            if (value instanceof Boolean) return ((Boolean) value).booleanValue();
        } catch (Throwable ignored) {}
        return true;
    }

    private static Object safeInjectTarget(Object bean, ClassLoader loader) {
        boolean advised;
        try {
            Class<?> advisedType = Class.forName(ADVISED, false, loader);
            advised = advisedType.isInstance(bean);
        } catch (Throwable e) {
            advised = false;
        }
        if (!advised) return bean;
        try {
            Object targetSource = invoke(bean, "getTargetSource");
            if (targetSource == null) return null;
            Object isStatic = invoke(targetSource, "isStatic");
            if (!Boolean.TRUE.equals(isStatic)) return null;
            return invoke(targetSource, "getTarget");
        } catch (Throwable e) {
            return null;
        }
    }

    private static Object resolveDependency(Object beanFactory, Field field, boolean required,
                                            String beanName, ClassLoader loader) throws Exception {
        Class<?> descriptorType = Class.forName(DEPENDENCY_DESCRIPTOR, false, loader);
        Object descriptor;
        try {
            Constructor<?> constructor = descriptorType.getConstructor(Field.class, boolean.class);
            constructor.setAccessible(true);
            descriptor = constructor.newInstance(field, Boolean.valueOf(required));
        } catch (NoSuchMethodException e) {
            Constructor<?> constructor =
                    descriptorType.getConstructor(Field.class, boolean.class, String.class);
            constructor.setAccessible(true);
            descriptor = constructor.newInstance(field, Boolean.valueOf(required), beanName);
        }
        return invoke(beanFactory, "resolveDependency", descriptor, beanName);
    }

    private static Object invoke(Object target, String name, Object... args) throws Exception {
        if (target == null) throw new IllegalStateException("null target for " + name);
        Method method = findCompatibleMethod(target.getClass(), name, args);
        if (method == null) {
            throw new NoSuchMethodException(target.getClass().getName() + "." + name);
        }
        try {
            method.setAccessible(true);
        } catch (Throwable ignored) {}
        try {
            return method.invoke(target, args);
        } catch (InvocationTargetException e) {
            Throwable cause = e.getCause();
            if (cause instanceof Error) throw (Error) cause;
            if (cause instanceof Exception) throw (Exception) cause;
            throw e;
        }
    }

    private static Method findCompatibleMethod(Class<?> type, String name, Object[] args) {
        Method best = null;
        for (Method method : type.getMethods()) {
            if (!method.getName().equals(name)) continue;
            Class<?>[] parameterTypes = method.getParameterTypes();
            if (parameterTypes.length != args.length) continue;
            boolean compatible = true;
            for (int i = 0; i < parameterTypes.length; i++) {
                if (!isCompatible(parameterTypes[i], args[i])) {
                    compatible = false;
                    break;
                }
            }
            if (!compatible) continue;
            if (best == null || isMoreSpecific(method.getParameterTypes(), best.getParameterTypes())) {
                best = method;
            }
        }
        return best;
    }

    private static boolean isCompatible(Class<?> parameterType, Object argument) {
        if (argument == null) return !parameterType.isPrimitive();
        if (parameterType.isInstance(argument)) return true;
        if (parameterType.isPrimitive()) {
            return wrapperOf(parameterType).isInstance(argument);
        }
        return false;
    }

    private static Class<?> wrapperOf(Class<?> primitive) {
        if (primitive == boolean.class) return Boolean.class;
        if (primitive == byte.class) return Byte.class;
        if (primitive == short.class) return Short.class;
        if (primitive == char.class) return Character.class;
        if (primitive == int.class) return Integer.class;
        if (primitive == long.class) return Long.class;
        if (primitive == float.class) return Float.class;
        if (primitive == double.class) return Double.class;
        return Void.class;
    }

    private static boolean isMoreSpecific(Class<?>[] candidate, Class<?>[] current) {
        boolean better = false;
        for (int i = 0; i < candidate.length; i++) {
            if (candidate[i] == current[i]) continue;
            if (current[i].isAssignableFrom(candidate[i])) {
                better = true;
            } else if (candidate[i].isAssignableFrom(current[i])) {
                return false;
            } else {
                return false;
            }
        }
        return better;
    }

    private static String join(List<String> values) {
        StringBuilder builder = new StringBuilder();
        for (int i = 0; i < values.size(); i++) {
            if (i > 0) builder.append("; ");
            builder.append(values.get(i));
        }
        return builder.toString();
    }

    private static String describe(Throwable error) {
        Throwable current = error;
        while (current instanceof InvocationTargetException && current.getCause() != null) {
            current = current.getCause();
        }
        String message = current.getMessage();
        String name = current.getClass().getName();
        return message == null || message.isEmpty() ? name : name + ": " + message;
    }
}
