package rtswatch;

import java.io.BufferedWriter;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.io.Writer;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Notes which methods were entered, and writes them out one window at a time.
 *
 * A window is a stretch of the JVM's life with a label: one test class, the start of one
 * application context, or the gaps between them.
 *
 * A framework can turn a call down before the method is entered, so two of its own classes
 * report too: a call a proxy is passing on counts as entered ({@link #advised}), and a method a
 * web request was mapped to is written out as such ({@link #mapped}).
 */
public final class Recorder {
    private static final int CHUNK = 1 << 12;
    private static final boolean[][] SEEN = new boolean[1 << 12][];
    private static final boolean[][] MAPPED = new boolean[1 << 12][];
    private static final List<String> NAMES = new ArrayList<>();
    private static final Map<String, Integer> IDS = new HashMap<>();
    /** A method a framework picked, with the class of the object it is for: its number or -1. */
    private static final Map<List<Object>, Integer> PICKED = new ConcurrentHashMap<>();
    private static Writer out;
    private static String label = "gap";

    private Recorder() {}

    static synchronized void open(String path) throws IOException {
        out = new BufferedWriter(
                new OutputStreamWriter(new FileOutputStream(path, true), StandardCharsets.UTF_8));
        Runtime.getRuntime().addShutdownHook(new Thread(() -> cut("gap"), "rtswatch"));
    }

    /** Gives a method its number. Called before the class that holds it can run. */
    public static synchronized int register(String method) {
        int id = NAMES.size();
        if (id >> 12 >= SEEN.length) {
            throw new IllegalStateException("too many methods to watch");
        }
        if (SEEN[id >> 12] == null) {
            SEEN[id >> 12] = new boolean[CHUNK];
            MAPPED[id >> 12] = new boolean[CHUNK];
        }
        NAMES.add(method);
        IDS.put(method, id);
        return id;
    }

    /** Called at the entry of every watched method. */
    public static void hit(int id) {
        boolean[] chunk = SEEN[id >> 12];
        if (!chunk[id & (CHUNK - 1)]) {
            chunk[id & (CHUNK - 1)] = true;
        }
    }

    /** Called when a proxy passes a call on towards {@code method} of {@code target}. */
    public static void advised(Method method, Object target) {
        int id = number(method, target == null ? null : target.getClass());
        if (id >= 0) {
            hit(id);
        }
    }

    /** Called when a web request has been mapped to {@code method}. */
    public static void mapped(Method method) {
        int id = number(method, null);
        if (id >= 0 && !MAPPED[id >> 12][id & (CHUNK - 1)]) {
            MAPPED[id >> 12][id & (CHUNK - 1)] = true;
        }
    }

    /**
     * The number of the watched method that a call to {@code method} on an object of class
     * {@code target} ends in, or -1. The method may be an interface's, and either class one a
     * framework made up at run time below the watched one.
     */
    private static int number(Method method, Class<?> target) {
        if (method == null) {
            return -1;
        }
        List<Object> key = Arrays.asList(method, target);
        Integer known = PICKED.get(key);
        if (known != null) {
            return known;
        }
        StringBuilder member = new StringBuilder("#").append(method.getName()).append('(');
        for (Class<?> parameter : method.getParameterTypes()) {
            describe(member, parameter);
        }
        describe(member.append(')'), method.getReturnType());
        int id = -1;
        for (Class<?> start : new Class<?>[] {target, method.getDeclaringClass()}) {
            for (Class<?> c = start; c != null && id < 0; c = c.getSuperclass()) {
                Integer found;
                synchronized (Recorder.class) {
                    found = IDS.get(c.getName().replace('.', '/') + member);
                }
                id = found == null ? -1 : found;
            }
        }
        PICKED.put(key, id);
        return id;
    }

    private static void describe(StringBuilder out, Class<?> type) {
        if (type.isArray()) {
            describe(out.append('['), type.getComponentType());
        } else if (!type.isPrimitive()) {
            out.append('L').append(type.getName().replace('.', '/')).append(';');
        } else {
            out.append(
                    type == void.class ? 'V'
                            : type == boolean.class ? 'Z'
                            : type == byte.class ? 'B'
                            : type == char.class ? 'C'
                            : type == short.class ? 'S'
                            : type == int.class ? 'I'
                            : type == long.class ? 'J'
                            : type == float.class ? 'F' : 'D');
        }
    }

    /** Ends the current window and starts one labelled {@code next}. */
    public static synchronized void cut(String next) {
        try {
            out.write("w " + label + "\n");
            for (int id = 0; id < NAMES.size(); id++) {
                boolean[] chunk = SEEN[id >> 12];
                if (chunk[id & (CHUNK - 1)]) {
                    chunk[id & (CHUNK - 1)] = false;
                    out.write("m " + NAMES.get(id) + "\n");
                }
                boolean[] mapped = MAPPED[id >> 12];
                if (mapped[id & (CHUNK - 1)]) {
                    mapped[id & (CHUNK - 1)] = false;
                    out.write("r " + NAMES.get(id) + "\n");
                }
            }
            out.flush();
        } catch (IOException e) {
            throw new IllegalStateException("rtswatch cannot write its windows", e);
        }
        label = next;
    }

    /** Renames the window that is open. */
    public static synchronized void relabel(String now) {
        label = now;
    }

    public static synchronized String label() {
        return label;
    }

    /** Writes one line of its own, outside any window. */
    public static synchronized void note(String line) {
        try {
            out.write(line + "\n");
            out.flush();
        } catch (IOException e) {
            throw new IllegalStateException("rtswatch cannot write its windows", e);
        }
    }
}
