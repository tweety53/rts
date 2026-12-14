package rtswatch;

import java.util.Arrays;
import java.util.HashSet;
import java.util.Set;
import org.springframework.context.ApplicationContext;
import org.springframework.core.Ordered;
import org.springframework.core.env.ConfigurableEnvironment;
import org.springframework.core.env.EnumerablePropertySource;
import org.springframework.core.env.Environment;
import org.springframework.core.env.PropertySource;
import org.springframework.test.context.TestContext;
import org.springframework.test.context.TestExecutionListener;
import org.springframework.test.context.support.TestPropertySourceUtils;

/**
 * Gives the start of each application context a window of its own, and notes how the context is
 * set up and which test classes use which context.
 */
public final class SpringWindows implements TestExecutionListener, Ordered {
    private static final Set<String> NOTED = new HashSet<>();

    @Override
    public int getOrder() {
        return Ordered.HIGHEST_PRECEDENCE;
    }

    @Override
    public void beforeTestClass(TestContext context) {
        see(context);
    }

    @Override
    public void prepareTestInstance(TestContext context) {
        see(context);
    }

    @Override
    public void beforeTestMethod(TestContext context) {
        see(context);
    }

    private static void see(TestContext context) {
        Class<?> top = context.getTestClass();
        while (top.getEnclosingClass() != null) {
            top = top.getEnclosingClass();
        }
        ApplicationContext application;
        if (context.hasApplicationContext()) {
            application = context.getApplicationContext();
        } else {
            String before = Recorder.label();
            Recorder.cut("start ?");
            try {
                application = context.getApplicationContext();
                Recorder.relabel("start " + id(application));
                Recorder.note("k " + id(application) + " " + setUp(application));
                for (String profile : profiles(application.getEnvironment())) {
                    Recorder.note("p " + id(application) + " " + profile);
                }
            } finally {
                Recorder.cut(before);
            }
        }
        String use = "u " + top.getName() + " " + id(application);
        synchronized (NOTED) {
            if (NOTED.add(use)) {
                Recorder.note(use);
            }
        }
    }

    /**
     * What tells this context from another that runs the same methods to start: its profiles, the
     * names of its property sources, and the properties a test gave it inline. The same from one
     * JVM to the next.
     */
    private static String setUp(ApplicationContext application) {
        StringBuilder text = new StringBuilder();
        Environment environment = application.getEnvironment();
        for (String profile : environment.getActiveProfiles()) {
            text.append(profile).append('\n');
        }
        if (environment instanceof ConfigurableEnvironment) {
            for (PropertySource<?> source : ((ConfigurableEnvironment) environment).getPropertySources()) {
                text.append(source.getName()).append('\n');
                if (TestPropertySourceUtils.INLINED_PROPERTIES_PROPERTY_SOURCE_NAME.equals(source.getName())
                        && source instanceof EnumerablePropertySource) {
                    String[] names = ((EnumerablePropertySource<?>) source).getPropertyNames().clone();
                    Arrays.sort(names);
                    for (String name : names) {
                        text.append(name).append('=').append(source.getProperty(name)).append('\n');
                    }
                }
            }
        }
        return Integer.toHexString(text.toString().hashCode());
    }

    /** The profiles that are on: the ones switched on, or with none of those the default ones. */
    private static String[] profiles(Environment environment) {
        String[] on = environment.getActiveProfiles();
        return on.length > 0 ? on : environment.getDefaultProfiles();
    }

    private static String id(ApplicationContext application) {
        return Integer.toHexString(System.identityHashCode(application)) + "." + application.getStartupDate();
    }
}
