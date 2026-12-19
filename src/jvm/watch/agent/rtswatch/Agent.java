package rtswatch;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.lang.instrument.ClassFileTransformer;
import java.lang.instrument.Instrumentation;
import java.lang.management.ManagementFactory;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;
import java.util.function.Consumer;
import java.util.function.ToIntFunction;

/**
 * Makes every method of the project's own classes report its entry to {@link Recorder}.
 *
 * The argument is a file of lines: {@code out=<directory for the windows>}, one
 * {@code dir=<class directory>} for each directory whose classes are watched, and
 * {@code root=<directory>} for where the project is. With {@code requests=<header>} a server is
 * watched per request, by the test the header names (see {@link Recorder#request}); with
 * {@code jobs=<pattern>}, what scheduled job classes run outside any request is kept per job
 * (see {@link Recorder#jobs}).
 */
public final class Agent {
    private Agent() {}

    public static void premain(String options, Instrumentation instrumentation) throws Exception {
        List<File> dirs = new ArrayList<>();
        File root = null;
        String out = null;
        String header = null;
        for (String line : Files.readAllLines(Paths.get(options), StandardCharsets.UTF_8)) {
            if (line.startsWith("out=")) {
                out = line.substring(4);
            } else if (line.startsWith("dir=")) {
                dirs.add(new File(line.substring(4)));
            } else if (line.startsWith("root=")) {
                root = new File(line.substring(5));
                Recorder.project(root);
            } else if (line.startsWith("requests=")) {
                header = line.substring(9);
            } else if (line.startsWith("jobs=")) {
                Recorder.jobs(line.substring(5));
            }
        }
        String jvm = ManagementFactory.getRuntimeMXBean().getName().replaceAll("[^0-9A-Za-z]", "_");
        Recorder.open(new File(out, jvm + ".windows").getPath());
        if (header != null) {
            Recorder.requests();
        }
        ToIntFunction<String> register = Recorder::register;
        Consumer<String> note = Recorder::note;
        instrumentation.addTransformer(
                (ClassFileTransformer)
                        new Isolated()
                                .loadClass("rtswatch.impl.Entries")
                                .getConstructor(
                                        List.class, File.class, String.class, ToIntFunction.class, Consumer.class)
                                .newInstance(dirs, root, header, register, note));
    }

    /**
     * Loads the code that rewrites classes, and the bytecode library it needs, from a corner of
     * this jar that no other class loader looks into. The tests' own class path often holds
     * another version of that library, which must neither be used here nor be replaced there.
     */
    private static final class Isolated extends ClassLoader {
        Isolated() {
            super(null);
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            String path = "/isolated/" + name.replace('.', '/') + ".class";
            try (InputStream in = Agent.class.getResourceAsStream(path)) {
                if (in == null) {
                    throw new ClassNotFoundException(name);
                }
                ByteArrayOutputStream bytes = new ByteArrayOutputStream();
                byte[] buffer = new byte[8192];
                for (int n = in.read(buffer); n > 0; n = in.read(buffer)) {
                    bytes.write(buffer, 0, n);
                }
                return defineClass(name, bytes.toByteArray(), 0, bytes.size());
            } catch (IOException e) {
                throw new ClassNotFoundException(name, e);
            }
        }
    }
}
