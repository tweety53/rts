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
import java.util.Set;
import java.util.TreeSet;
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
 *
 * The SQL a window sends to a database is noted by the names in it ({@link #sql}): they say
 * which tables it works with, and so which database migrations can matter to it.
 */
public final class Recorder {
    private static final int CHUNK = 1 << 12;
    private static final boolean[][] SEEN = new boolean[1 << 12][];
    private static final boolean[][] MAPPED = new boolean[1 << 12][];
    private static final List<String> NAMES = new ArrayList<>();
    private static final Map<String, Integer> IDS = new HashMap<>();
    /** A method a framework picked, with the class of the object it is for: its number or -1. */
    private static final Map<List<Object>, Integer> PICKED = new ConcurrentHashMap<>();
    /** A statement -> the lines that say what it names. Not kept beyond a fair number. */
    private static final Map<String, String[]> STATEMENTS = new ConcurrentHashMap<>();
    private static final int STATEMENTS_KEPT = 20000;
    /** Words that say a statement changes or removes what is there, wherever they stand in it. */
    private static final List<String> CHANGES = Arrays.asList("update", "delete", "truncate", "merge", "drop", "alter");
    /** The statements the open window has sent so far, and the lines for what they name. */
    private static final Set<String> SENT = ConcurrentHashMap.newKeySet();
    private static final Set<String> NAMED = ConcurrentHashMap.newKeySet();
    /** First words of statements that ask a database what it holds. */
    private static final List<String> ASKS = Arrays.asList("show", "describe", "desc", "pragma");
    /** The line that stands for every name there is. */
    private static final String EVERYTHING = "t *";
    /** Marks a name in what a library sent with no code of the project behind it. */
    private static final String ALONE = "~";
    private static final Map<Class<?>, Boolean> OF_THE_PROJECT = new ConcurrentHashMap<>();
    private static volatile String project;
    private static volatile boolean sqlSeen;
    private static Writer out;
    private static volatile String label = "gap";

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

    /**
     * Called when a statement is handed to a database driver, by every layer it passes.
     *
     * What a migration tool sends is the migrations themselves, which says nothing of what the
     * window works with; that the tool ran in the window is noted as such. What
     * a driver sends by itself, to look up a type or to answer a question about the database,
     * is not the window's either: the question is, and it is reported on its own
     * ({@link #catalog}). What a library sends with no code of the project behind it is marked
     * as such ({@code t ~users}).
     */
    public static void sql(String statement) {
        if (statement == null || SENT.contains(statement)) {
            return;
        }
        if (!sqlSeen) {
            sqlSeen = true;
            note("j sql");
        }
        StackTraceElement[] stack = new Throwable().getStackTrace();
        if (byATool(stack)) {
            return;
        }
        // Above this method: the class that was handed the statement, then whoever handed it.
        if (stack.length > 2 && library(stack[1]).equals(library(stack[2]))) {
            return;
        }
        String[] lines = STATEMENTS.get(statement);
        if (lines == null) {
            lines = named(statement);
            if (STATEMENTS.size() < STATEMENTS_KEPT) {
                STATEMENTS.put(statement, lines);
            }
        }
        if (forTheProject()) {
            // Whoever else sends it in this window adds nothing.
            SENT.add(statement);
            NAMED.addAll(Arrays.asList(lines));
            return;
        }
        for (String line : lines) {
            NAMED.add(line.substring(0, 2) + ALONE + line.substring(2));
        }
    }

    /**
     * Called when a driver is asked what the database holds: its tables, their columns. The
     * answer can depend on anything a migration does.
     */
    public static void catalog() {
        if (NAMED.contains(EVERYTHING) || byATool(new Throwable().getStackTrace())) {
            return;
        }
        NAMED.add(forTheProject() ? EVERYTHING : "t " + ALONE + "*");
    }

    /**
     * Whether code of the project is among the callers: a class that was loaded from under the
     * project's directory, where a build leaves its own classes and archives, and not from
     * where it keeps the libraries. The watching's own classes are left there too, and are no
     * part of the project.
     */
    private static boolean forTheProject() {
        return StackWalker.getInstance(StackWalker.Option.RETAIN_CLASS_REFERENCE)
                .walk(frames -> frames.anyMatch(frame -> ofTheProject(frame.getDeclaringClass())));
    }

    private static boolean ofTheProject(Class<?> type) {
        Boolean known = OF_THE_PROJECT.get(type);
        if (known == null) {
            known = !type.getName().startsWith("rtswatch.") && underTheProject(type);
            OF_THE_PROJECT.put(type, known);
        }
        return known;
    }

    /** Whether a migration tool is at work, which the window is noted for. */
    private static boolean byATool(StackTraceElement[] stack) {
        for (StackTraceElement frame : stack) {
            String from = frame.getClassName();
            if (from.startsWith("org.flywaydb.") || from.startsWith("liquibase.")) {
                NAMED.add("x migrated");
                return true;
            }
        }
        return false;
    }

    /** The first two parts of the name of the class a frame is in. */
    private static String library(StackTraceElement frame) {
        String name = frame.getClassName();
        int first = name.indexOf('.');
        int second = first < 0 ? -1 : name.indexOf('.', first + 1);
        return second < 0 ? name : name.substring(0, second);
    }

    /**
     * A line for every name in the statement: every run of letters, digits and underscores
     * that is not a number, in lower case, with the names a dot joins it to
     * ({@code information_schema.tables}). {@code t} where the statement reads or adds rows,
     * {@code T} where it can change or remove some. A name that only stands inside quoted text
     * is marked with a quote: it can name a table, and is nothing the statement asks.
     *
     * A {@code TRUNCATE ... CASCADE} names nothing: it leaves its tables empty however they are
     * made, and whatever hangs on them. A statement that asks what the database holds stands
     * for every name.
     */
    private static String[] named(String statement) {
        Set<String> names = new TreeSet<>();
        Set<String> quoted = new TreeSet<>();
        String first = null;
        int from = -1;
        boolean number = true;
        boolean inQuotes = false;
        int length = statement.length();
        for (int i = 0; i <= length; i++) {
            char c = i < length ? statement.charAt(i) : ' ';
            // A dot between two names joins them: the first says where the second is kept.
            boolean joins = c == '.' && from >= 0 && i + 1 < length && inAName(statement.charAt(i + 1));
            if (inAName(c) || joins) {
                if (from < 0) {
                    from = i;
                    number = true;
                }
                number &= Character.isDigit(c) || c == '.';
                continue;
            }
            if (from >= 0) {
                if (!number) {
                    String name = statement.substring(from, i).toLowerCase(java.util.Locale.ROOT);
                    (inQuotes ? quoted : names).add(name);
                    if (first == null && !inQuotes) {
                        first = name;
                    }
                }
                from = -1;
            }
            // A doubled quote inside quoted text ends it and starts it again.
            if (c == '\'') {
                inQuotes = !inQuotes;
            }
        }
        if ("truncate".equals(first) && names.contains("cascade")) {
            return new String[0];
        }
        if (ASKS.contains(first)) {
            return new String[] {EVERYTHING};
        }
        boolean changes = false;
        for (String word : CHANGES) {
            changes |= names.contains(word);
        }
        String kind = changes ? "T " : "t ";
        quoted.removeAll(names);
        List<String> lines = new ArrayList<>();
        for (String name : names) {
            lines.add(kind + name);
        }
        for (String name : quoted) {
            lines.add(kind + "'" + name);
        }
        return lines.toArray(new String[0]);
    }

    private static boolean underTheProject(Class<?> type) {
        String root = project;
        java.security.CodeSource source = type.getProtectionDomain().getCodeSource();
        if (root == null || source == null || source.getLocation() == null) {
            return false;
        }
        try {
            String from = new java.io.File(source.getLocation().toURI()).getCanonicalPath();
            return from.startsWith(root);
        } catch (Exception e) {
            return false;
        }
    }

    /** Says where the project is: its own classes are loaded from below there. */
    public static void project(java.io.File root) {
        try {
            project = root.getCanonicalPath() + java.io.File.separator;
        } catch (IOException e) {
            project = null;
        }
    }

    private static boolean inAName(char c) {
        return Character.isLetterOrDigit(c) || c == '_';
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
            for (String line : new TreeSet<>(NAMED)) {
                out.write(line + "\n");
            }
            NAMED.clear();
            SENT.clear();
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

    public static String label() {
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
