package org.springframework.context.support;

import java.util.LinkedHashSet;
import java.util.Set;

/** 测试桩：只提供 Echo Agent 反射读取的 applicationContexts 字段，避免依赖完整 Spring。 */
public final class LiveBeansView {
    private static final Set<Object> applicationContexts = new LinkedHashSet<Object>();

    public static void register(Object context) {
        applicationContexts.add(context);
    }
}
