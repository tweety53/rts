package rtswatch.impl;

import java.io.File;
import java.lang.instrument.ClassFileTransformer;
import java.net.MalformedURLException;
import java.net.URL;
import java.security.CodeSource;
import java.security.ProtectionDomain;
import java.io.InputStream;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.function.Consumer;
import java.util.function.ToIntFunction;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

/**
 * Puts a call that reports the method at the start of every method of the watched classes,
 * makes the two classes of Spring's that pick a method before it is called report what they
 * picked, and makes every database driver report the SQL it is handed.
 */
public final class Entries implements ClassFileTransformer {
    /** Holds the method a web request was mapped to; made afresh for every such request. */
    private static final String MAPPED = "org/springframework/web/method/HandlerMethod";
    /** What every call through a proxy with something around it goes through. */
    private static final String ADVISED = "org/springframework/aop/framework/ReflectiveMethodInvocation";
    /** Where Tomcat starts on every request, before any filter. */
    private static final String SERVED = "org/apache/catalina/connector/CoyoteAdapter";
    private static final String SERVED_METHOD = "(Lorg/apache/coyote/Request;Lorg/apache/coyote/Response;)V";

    /** What SQL goes through on its way to a database, whoever wrote the driver. */
    private static final List<String> SQL_TYPES = Arrays.asList(
            "java/sql/Connection", "java/sql/Statement", "java/sql/PreparedStatement", "java/sql/CallableStatement");
    /** The methods of those types that take a statement as text. */
    private static final List<String> SQL_METHODS = Arrays.asList(
            "prepareStatement", "prepareCall", "nativeSQL", "execute", "executeQuery", "executeUpdate",
            "executeLargeUpdate", "addBatch");
    /** What answers questions about the database itself: every answer that is a set of rows. */
    private static final String CATALOG = "java/sql/DatabaseMetaData";
    /** Ways to a database that do not go through those types: what they send is not seen. */
    private static final List<String> OTHER_WAYS = Arrays.asList("io/r2dbc/spi/", "io/vertx/sqlclient/");
    private static final byte[] SQL_PACKAGE = "java/sql/".getBytes(java.nio.charset.StandardCharsets.US_ASCII);
    /** Types of the platform itself, which are no driver's. */
    private static final List<String> PLATFORM = Arrays.asList("java/", "javax/", "jdk/", "sun/", "kotlin/");

    private final List<File> dirs;
    private final List<String> locations = new ArrayList<>();
    /** The header naming the test a request is for, when watching per request; else null. */
    private final String header;
    /** Where the project is, or null when that is not known. */
    private final String project;
    /** A kind of type and a type -> whether the type is of that kind. */
    private final Map<String, Boolean> aboveKnown = new ConcurrentHashMap<>();
    private volatile boolean otherWayNoted;
    private final ToIntFunction<String> register;
    private final Consumer<String> note;

    public Entries(
            List<File> dirs, File root, String header, ToIntFunction<String> register, Consumer<String> note)
            throws MalformedURLException {
        this.dirs = dirs;
        this.header = header;
        String project = root == null ? null : root.toURI().toURL().toString();
        this.project = project == null || project.endsWith("/") ? project : project + "/";
        for (File dir : dirs) {
            String location = dir.toURI().toURL().toString();
            locations.add(location.endsWith("/") ? location : location + "/");
        }
        this.register = register;
        this.note = note;
    }

    @Override
    public byte[] transform(
            ClassLoader loader, String name, Class<?> redefined, ProtectionDomain domain, byte[] bytes) {
        if (MAPPED.equals(name)) {
            return reporting(bytes, name, "createWithResolvedBean");
        }
        if (ADVISED.equals(name)) {
            return reporting(bytes, name, "proceed");
        }
        if (name == null) {
            return null;
        }
        if (header != null && SERVED.equals(name)) {
            return served(bytes);
        }
        if (!watched(domain, name)) {
            return sqlReporting(loader, name, bytes);
        }
        try {
            ClassReader reader = new ClassReader(bytes);
            ClassWriter writer = new ClassWriter(reader, 0);
            reader.accept(new Marked(writer, name), 0);
            return writer.toByteArray();
        } catch (Throwable problem) {
            // The class runs as it is; whoever reads the windows must not trust them for it.
            note.accept("! " + name + " " + problem);
            return null;
        }
    }

    /**
     * Whether the class comes from a file in one of the watched directories: loaded from
     * there, or from an archive the build made of them, which is somewhere in the project. A
     * class a framework makes up while running (a proxy) says it comes from the same place as
     * the class it stands for, but has no file there.
     */
    private boolean watched(ProtectionDomain domain, String name) {
        CodeSource source = domain == null ? null : domain.getCodeSource();
        URL location = source == null ? null : source.getLocation();
        if (location == null) {
            return false;
        }
        String from = location.toString();
        String at = from.endsWith("/") ? from : from + "/";
        for (int i = 0; i < dirs.size(); i++) {
            if (at.equals(locations.get(i))) {
                return new File(dirs.get(i), name + ".class").isFile();
            }
        }
        if (project == null || !inTheProject(from)) {
            return false;
        }
        for (File dir : dirs) {
            if (new File(dir, name + ".class").isFile()) {
                return true;
            }
        }
        return false;
    }

    /**
     * Whether an archive the class was loaded from is somewhere in the project: a file there,
     * or a part of one (Spring Boot's {@code jar:nested:/<project>/app.jar/!BOOT-INF/classes/!/}).
     */
    private boolean inTheProject(String from) {
        if (from.startsWith(project)) {
            return !from.endsWith("/");
        }
        String path = project.substring("file:".length());
        return from.startsWith("jar:nested:" + path) || from.startsWith("jar:file:" + path);
    }

    /**
     * Makes Tomcat hand the header naming a request's test to {@link rtswatch.Recorder#request}
     * as it starts on the request. Without that nothing can be told per request, and the
     * windows say so.
     */
    private byte[] served(byte[] bytes) {
        final boolean[] placed = {false};
        try {
            ClassReader reader = new ClassReader(bytes);
            ClassWriter writer = new ClassWriter(reader, 0);
            reader.accept(
                    new ClassVisitor(Opcodes.ASM9, writer) {
                        @Override
                        public MethodVisitor visitMethod(
                                int access, String method, String descriptor, String signature, String[] exceptions) {
                            MethodVisitor next = super.visitMethod(access, method, descriptor, signature, exceptions);
                            if (!method.equals("service") || !descriptor.equals(SERVED_METHOD)) {
                                return next;
                            }
                            placed[0] = true;
                            return new MethodVisitor(Opcodes.ASM9, next) {
                                @Override
                                public void visitCode() {
                                    super.visitCode();
                                    super.visitVarInsn(Opcodes.ALOAD, 1);
                                    super.visitLdcInsn(header);
                                    super.visitMethodInsn(
                                            Opcodes.INVOKEVIRTUAL,
                                            "org/apache/coyote/Request",
                                            "getHeader",
                                            "(Ljava/lang/String;)Ljava/lang/String;",
                                            false);
                                    super.visitMethodInsn(
                                            Opcodes.INVOKESTATIC, "rtswatch/Recorder", "request", "(Ljava/lang/String;)V", false);
                                }

                                @Override
                                public void visitMaxs(int stack, int locals) {
                                    super.visitMaxs(Math.max(stack, 2), locals);
                                }
                            };
                        }
                    },
                    0);
            if (placed[0]) {
                return writer.toByteArray();
            }
            note.accept("! unwatched " + SERVED);
        } catch (Throwable problem) {
            note.accept("! unwatched " + SERVED + " " + problem);
        }
        return null;
    }

    /**
     * Makes a database driver's class report every statement it is handed as text. A class
     * that is none is left as it is.
     */
    private byte[] sqlReporting(ClassLoader loader, String name, byte[] bytes) {
        try {
            for (String way : OTHER_WAYS) {
                if (name.startsWith(way) && !otherWayNoted) {
                    otherWayNoted = true;
                    note.accept("j blind " + name);
                }
            }
            if (starts(name, PLATFORM) || !mentions(bytes, SQL_PACKAGE)) {
                return null;
            }
            ClassReader reader = new ClassReader(bytes);
            if ((reader.getAccess() & Opcodes.ACC_INTERFACE) != 0) {
                return null;
            }
            boolean statements = below(loader, reader, SQL_TYPES);
            boolean catalog = below(loader, reader, Arrays.asList(CATALOG));
            if (!statements && !catalog) {
                return null;
            }
            ClassWriter writer = new ClassWriter(reader, 0);
            reader.accept(
                    new ClassVisitor(Opcodes.ASM9, writer) {
                        @Override
                        public MethodVisitor visitMethod(
                                int access, String method, String descriptor, String signature, String[] exceptions) {
                            MethodVisitor next = super.visitMethod(access, method, descriptor, signature, exceptions);
                            int unusable = Opcodes.ACC_STATIC | Opcodes.ACC_ABSTRACT | Opcodes.ACC_NATIVE;
                            boolean handed = statements
                                    && SQL_METHODS.contains(method)
                                    && descriptor.startsWith("(Ljava/lang/String;");
                            boolean asked = catalog && descriptor.endsWith(")Ljava/sql/ResultSet;");
                            if (!handed && !asked || (access & unusable) != 0) {
                                return next;
                            }
                            return new MethodVisitor(Opcodes.ASM9, next) {
                                @Override
                                public void visitCode() {
                                    super.visitCode();
                                    if (handed) {
                                        super.visitVarInsn(Opcodes.ALOAD, 1);
                                        super.visitMethodInsn(
                                                Opcodes.INVOKESTATIC, "rtswatch/Recorder", "sql", "(Ljava/lang/String;)V", false);
                                    } else {
                                        super.visitMethodInsn(
                                                Opcodes.INVOKESTATIC, "rtswatch/Recorder", "catalog", "()V", false);
                                    }
                                }

                                @Override
                                public void visitMaxs(int stack, int locals) {
                                    super.visitMaxs(Math.max(stack, 1), locals);
                                }
                            };
                        }
                    },
                    0);
            return writer.toByteArray();
        } catch (Throwable problem) {
            // What this class is handed goes unseen: nothing can be said of the SQL of this JVM.
            note.accept("j blind " + name + " " + problem);
            return null;
        }
    }

    /**
     * Whether the bytes of a class hold the text. A class SQL goes through names the SQL
     * package somewhere: in a type it implements, in what a method of it takes or throws.
     */
    private static boolean mentions(byte[] bytes, byte[] text) {
        outer:
        for (int i = 0; i <= bytes.length - text.length; i++) {
            for (int j = 0; j < text.length; j++) {
                if (bytes[i + j] != text[j]) {
                    continue outer;
                }
            }
            return true;
        }
        return false;
    }

    private static boolean starts(String name, List<String> prefixes) {
        for (String prefix : prefixes) {
            if (name.startsWith(prefix)) {
                return true;
            }
        }
        return false;
    }

    /** Whether the class has one of the types above it, however far. */
    private boolean below(ClassLoader loader, ClassReader reader, List<String> types) throws java.io.IOException {
        String above = reader.getSuperName();
        if (above != null && isBelow(loader, above, types)) {
            return true;
        }
        for (String type : reader.getInterfaces()) {
            if (isBelow(loader, type, types)) {
                return true;
            }
        }
        return false;
    }

    private boolean isBelow(ClassLoader loader, String type, List<String> types) throws java.io.IOException {
        if (types.contains(type)) {
            return true;
        }
        if (starts(type, PLATFORM)) {
            return false;
        }
        String key = types.get(0) + " " + type;
        Boolean known = aboveKnown.get(key);
        if (known != null) {
            return known;
        }
        // A cycle cannot load; this only keeps a broken class file from recursing forever.
        aboveKnown.put(key, false);
        boolean found = false;
        String path = type + ".class";
        try (InputStream in =
                loader == null ? ClassLoader.getSystemResourceAsStream(path) : loader.getResourceAsStream(path)) {
            if (in != null) {
                found = below(loader, new ClassReader(in), types);
            }
        }
        aboveKnown.put(key, found);
        return found;
    }

    /**
     * Makes the method {@code at} of a framework's class {@code owner} report the method it is
     * about to have called. If that cannot be done, what the framework turns down would go
     * unseen, and whoever reads the windows must not trust any of them.
     */
    private byte[] reporting(byte[] bytes, final String owner, final String at) {
        final boolean[] placed = {false};
        try {
            ClassReader reader = new ClassReader(bytes);
            ClassWriter writer = new ClassWriter(reader, 0);
            ClassVisitor hooked = new ClassVisitor(Opcodes.ASM9, writer) {
                @Override
                public MethodVisitor visitMethod(
                        int access, String name, String descriptor, String signature, String[] exceptions) {
                    MethodVisitor next = super.visitMethod(access, name, descriptor, signature, exceptions);
                    int unusable = Opcodes.ACC_STATIC | Opcodes.ACC_ABSTRACT;
                    if (!name.equals(at) || !descriptor.startsWith("()") || (access & unusable) != 0) {
                        return next;
                    }
                    placed[0] = true;
                    return new MethodVisitor(Opcodes.ASM9, next) {
                        @Override
                        public void visitCode() {
                            super.visitCode();
                            super.visitVarInsn(Opcodes.ALOAD, 0);
                            super.visitMethodInsn(
                                    Opcodes.INVOKEVIRTUAL, owner, "getMethod", "()Ljava/lang/reflect/Method;", false);
                            if (owner.equals(ADVISED)) {
                                super.visitVarInsn(Opcodes.ALOAD, 0);
                                super.visitMethodInsn(
                                        Opcodes.INVOKEVIRTUAL, owner, "getThis", "()Ljava/lang/Object;", false);
                                super.visitMethodInsn(
                                        Opcodes.INVOKESTATIC,
                                        "rtswatch/Recorder",
                                        "advised",
                                        "(Ljava/lang/reflect/Method;Ljava/lang/Object;)V",
                                        false);
                            } else {
                                super.visitMethodInsn(
                                        Opcodes.INVOKESTATIC,
                                        "rtswatch/Recorder",
                                        "mapped",
                                        "(Ljava/lang/reflect/Method;)V",
                                        false);
                            }
                        }

                        @Override
                        public void visitMaxs(int stack, int locals) {
                            super.visitMaxs(Math.max(stack, 2), locals);
                        }
                    };
                }
            };
            reader.accept(hooked, 0);
            if (placed[0]) {
                return writer.toByteArray();
            }
            note.accept("! unwatched " + owner);
        } catch (Throwable problem) {
            note.accept("! unwatched " + owner + " " + problem);
        }
        return null;
    }

    private final class Marked extends ClassVisitor {
        private final String owner;

        Marked(ClassVisitor next, String owner) {
            super(Opcodes.ASM9, next);
            this.owner = owner;
        }

        @Override
        public MethodVisitor visitMethod(
                int access, String name, String descriptor, String signature, String[] exceptions) {
            MethodVisitor next = super.visitMethod(access, name, descriptor, signature, exceptions);
            final String method = owner + "#" + name + descriptor;
            return new MethodVisitor(Opcodes.ASM9, next) {
                @Override
                public void visitCode() {
                    super.visitCode();
                    super.visitLdcInsn(register.applyAsInt(method));
                    super.visitMethodInsn(Opcodes.INVOKESTATIC, "rtswatch/Recorder", "hit", "(I)V", false);
                }

                @Override
                public void visitMaxs(int stack, int locals) {
                    super.visitMaxs(Math.max(stack, 1), locals);
                }
            };
        }
    }
}
