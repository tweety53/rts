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
 *
 * A running server can be watched per request instead ({@link #request}): what a request's
 * thread runs is noted under the test the request names, what ran before the first request
 * came under {@code start}, and everything else (background work, requests naming no test) in
 * the window that stays open. Work outside any
 * request under a method of a declared scheduled job ({@link #jobs}) is noted under that job.
 */
public final class Recorder {
    private static final int CHUNK = 1 << 12;
    /** What the open window saw; in requests mode, what no request naming a test saw. */
    private static final Bucket WINDOW = new Bucket();
    /** In requests mode: test -> what requests naming it saw. */
    private static final Map<String, Bucket> TESTS = new ConcurrentHashMap<>();
    /** Scheduled job class -> what its runs saw, outside any request. */
    private static final Map<String, Bucket> JOBS = new ConcurrentHashMap<>();
    /** The binary names (`a/b/C`) of the declared scheduled job classes, or null. */
    private static volatile java.util.regex.Pattern jobs;
    /** The methods of job classes, by number, besides what sets them up. */
    private static final Bucket JOB_METHODS = new Bucket();
    /** Whether the thread has entered a method of a job class outside any request. */
    private static final ThreadLocal<Boolean> RAN_JOB = new ThreadLocal<>();
    /** What the thread's current request names, or null. */
    private static final ThreadLocal<Bucket> CURRENT = new ThreadLocal<>();
    private static final List<String> NAMES = new ArrayList<>();
    private static final Map<String, Integer> IDS = new HashMap<>();
    /** A method a framework picked, with the class of the object it is for: its number or -1. */
    private static final Map<List<Object>, Integer> PICKED = new ConcurrentHashMap<>();
    /** A statement -> the lines that say what it names. Not kept beyond a fair number. */
    private static final Map<String, String[]> STATEMENTS = new ConcurrentHashMap<>();
    private static final int STATEMENTS_KEPT = 20000;
    /** Words that say a statement changes or removes what is there, wherever they stand in it. */
    private static final List<String> CHANGES = Arrays.asList("update", "delete", "truncate", "merge", "drop", "alter");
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
    /** In requests mode: whether a request has come, which ends the window {@code start}. */
    private static volatile boolean started;

    private Recorder() {}

    /** What one window, or one test's requests, saw. */
    private static final class Bucket {
        final boolean[][] seen = new boolean[1 << 12][];
        final boolean[][] mapped = new boolean[1 << 12][];
        /** The statements sent so far, and the lines for what they name. */
        final Set<String> sent = ConcurrentHashMap.newKeySet();
        final Set<String> named = ConcurrentHashMap.newKeySet();

        void mark(boolean[][] marks, int id) {
            boolean[] chunk = marks[id >> 12];
            if (chunk == null) {
                synchronized (this) {
                    chunk = marks[id >> 12];
                    if (chunk == null) {
                        chunk = new boolean[CHUNK];
                        marks[id >> 12] = chunk;
                    }
                }
            }
            if (!chunk[id & (CHUNK - 1)]) {
                chunk[id & (CHUNK - 1)] = true;
            }
        }

        /**
         * Writes the window out under {@code label} and forgets it. A test's requests that saw
         * nothing new since the last time are not written again.
         */
        void write(String label, boolean always) throws IOException {
            StringBuilder lines = new StringBuilder();
            for (int id = 0; id < NAMES.size(); id++) {
                if (take(seen, id)) {
                    lines.append("m ").append(NAMES.get(id)).append('\n');
                }
                if (take(mapped, id)) {
                    lines.append("r ").append(NAMES.get(id)).append('\n');
                }
            }
            for (String line : new TreeSet<>(named)) {
                lines.append(line).append('\n');
            }
            named.clear();
            sent.clear();
            if (always || lines.length() > 0) {
                out.write("w " + label + "\n" + lines);
            }
        }

        /** Whether {@code id} is marked as seen. */
        boolean has(int id) {
            boolean[] chunk = seen[id >> 12];
            return chunk != null && chunk[id & (CHUNK - 1)];
        }

        private static boolean take(boolean[][] marks, int id) {
            boolean[] chunk = marks[id >> 12];
            if (chunk == null || !chunk[id & (CHUNK - 1)]) {
                return false;
            }
            chunk[id & (CHUNK - 1)] = false;
            return true;
        }
    }

    private static Bucket current() {
        Bucket bucket = CURRENT.get();
        if (bucket != null) {
            return bucket;
        }
        if (RAN_JOB.get() == null) {
            return WINDOW;
        }
        String job = outermostJob();
        return job == null ? WINDOW : JOBS.computeIfAbsent(job, key -> new Bucket());
    }

    /** The outermost job class with a method on the thread's stack, or null. */
    private static String outermostJob() {
        java.util.regex.Pattern pattern = jobs;
        return StackWalker.getInstance().walk(frames -> frames
                .map(frame -> frame.getClassName().replace('.', '/'))
                .map(name -> name.indexOf('$') < 0 ? name : name.substring(0, name.indexOf('$')))
                .filter(name -> pattern.matcher(name).matches())
                .reduce((inner, outer) -> outer)
                .orElse(null));
    }

    /**
     * Declares the scheduled jobs: classes whose binary name ({@code a/b/C}) matches
     * {@code pattern}. What a thread runs outside any request under a method of one is that
     * job's, written as {@code job <class>}.
     */
    static void jobs(String pattern) {
        jobs = java.util.regex.Pattern.compile(pattern);
    }

    /**
     * Watches per request from now on: the window that stays open is labelled {@code start}
     * until the first request comes and {@code unattributed} after, and is written out with every test's requests every few seconds,
     * so that a server stopped without its shutdown hooks loses little.
     */
    static void requests() {
        label = "start";
        Thread flusher = new Thread(() -> {
            while (true) {
                try {
                    Thread.sleep(5000);
                } catch (InterruptedException e) {
                    return;
                }
                cut(null);
            }
        }, "rtswatch-flush");
        flusher.setDaemon(true);
        flusher.start();
    }

    /**
     * Called as a server starts on a request, with the value of the header naming the test
     * that sent it ({@code encodeURIComponent} of the test's id), or null. Everything the
     * thread runs until its next request is that test's.
     */
    public static void request(String test) {
        if (!started) {
            started();
        }
        if (test == null || test.isEmpty()) {
            CURRENT.remove();
            return;
        }
        String id;
        try {
            id = java.net.URLDecoder.decode(test, StandardCharsets.UTF_8);
        } catch (IllegalArgumentException e) {
            id = test;
        }
        CURRENT.set(TESTS.computeIfAbsent(id.replace('\n', ' '), key -> new Bucket()));
    }

    /** Ends the start: what was not noted before the first request is {@code unattributed}. */
    private static synchronized void started() {
        if (!started) {
            cut("unattributed");
            started = true;
        }
    }

    static synchronized void open(String path) throws IOException {
        out = new BufferedWriter(
                new OutputStreamWriter(new FileOutputStream(path, true), StandardCharsets.UTF_8));
        Runtime.getRuntime().addShutdownHook(new Thread(() -> cut("gap"), "rtswatch"));
    }

    /** Gives a method its number. Called before the class that holds it can run. */
    public static synchronized int register(String method) {
        int id = NAMES.size();
        if (id >> 12 >= WINDOW.seen.length) {
            throw new IllegalStateException("too many methods to watch");
        }
        NAMES.add(method);
        IDS.put(method, id);
        java.util.regex.Pattern pattern = jobs;
        int hash = method.indexOf('#');
        if (pattern != null && hash > 0 && method.charAt(hash + 1) != '<') {
            String owner = method.substring(0, hash);
            int nested = owner.indexOf('$');
            if (pattern.matcher(nested < 0 ? owner : owner.substring(0, nested)).matches()) {
                JOB_METHODS.mark(JOB_METHODS.seen, id);
            }
        }
        return id;
    }

    /** Called at the entry of every watched method. */
    public static void hit(int id) {
        if (jobs != null && CURRENT.get() == null && JOB_METHODS.has(id)) {
            RAN_JOB.set(Boolean.TRUE);
        }
        Bucket bucket = current();
        bucket.mark(bucket.seen, id);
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
        if (id >= 0) {
            Bucket bucket = current();
            bucket.mark(bucket.mapped, id);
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
        Bucket bucket = current();
        if (statement == null || bucket.sent.contains(statement)) {
            return;
        }
        if (!sqlSeen) {
            sqlSeen = true;
            note("j sql");
        }
        StackTraceElement[] stack = new Throwable().getStackTrace();
        if (byATool(stack, bucket)) {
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
            bucket.sent.add(statement);
            bucket.named.addAll(Arrays.asList(lines));
            return;
        }
        for (String line : lines) {
            bucket.named.add(line.substring(0, 2) + ALONE + line.substring(2));
        }
    }

    /**
     * Called when a driver is asked what the database holds: its tables, their columns. The
     * answer can depend on anything a migration does.
     */
    public static void catalog() {
        Bucket bucket = current();
        if (bucket.named.contains(EVERYTHING) || byATool(new Throwable().getStackTrace(), bucket)) {
            return;
        }
        bucket.named.add(forTheProject() ? EVERYTHING : "t " + ALONE + "*");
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
    private static boolean byATool(StackTraceElement[] stack, Bucket bucket) {
        for (StackTraceElement frame : stack) {
            String from = frame.getClassName();
            if (from.startsWith("org.flywaydb.") || from.startsWith("liquibase.")) {
                bucket.named.add("x migrated");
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
        String location = source.getLocation().toString();
        // A part of an archive, as Spring Boot loads its application: the archive's path.
        for (String archive : new String[] {"jar:nested:", "jar:file:"}) {
            if (location.startsWith(archive)) {
                return java.net.URLDecoder.decode(location.substring(archive.length()), StandardCharsets.UTF_8)
                        .startsWith(root);
            }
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

    /**
     * Ends the current window and starts one labelled {@code next} (null: the same label again);
     * writes every test's requests.
     */
    public static synchronized void cut(String next) {
        try {
            WINDOW.write(label, TESTS.isEmpty());
            for (Map.Entry<String, Bucket> test : TESTS.entrySet()) {
                test.getValue().write("test " + test.getKey(), false);
            }
            for (Map.Entry<String, Bucket> job : JOBS.entrySet()) {
                job.getValue().write("job " + job.getKey(), false);
            }
            out.flush();
        } catch (IOException e) {
            throw new IllegalStateException("rtswatch cannot write its windows", e);
        }
        if (next != null) {
            label = next;
        }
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
