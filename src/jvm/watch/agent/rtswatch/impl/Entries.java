package rtswatch.impl;

import java.io.File;
import java.lang.instrument.ClassFileTransformer;
import java.net.MalformedURLException;
import java.net.URL;
import java.security.CodeSource;
import java.security.ProtectionDomain;
import java.util.ArrayList;
import java.util.List;
import java.util.function.Consumer;
import java.util.function.ToIntFunction;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

/**
 * Puts a call that reports the method at the start of every method of the watched classes, and
 * makes the two classes of Spring's that pick a method before it is called report what they
 * picked.
 */
public final class Entries implements ClassFileTransformer {
    /** Holds the method a web request was mapped to; made afresh for every such request. */
    private static final String MAPPED = "org/springframework/web/method/HandlerMethod";
    /** What every call through a proxy with something around it goes through. */
    private static final String ADVISED = "org/springframework/aop/framework/ReflectiveMethodInvocation";

    private final List<File> dirs;
    private final List<String> locations = new ArrayList<>();
    private final ToIntFunction<String> register;
    private final Consumer<String> note;

    public Entries(List<File> dirs, ToIntFunction<String> register, Consumer<String> note)
            throws MalformedURLException {
        this.dirs = dirs;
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
        if (name == null || !watched(domain, name)) {
            return null;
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
     * Whether the class comes from a file in one of the watched directories. A class a
     * framework makes up while running (a proxy) says it comes from the same place as the
     * class it stands for, but has no file there.
     */
    private boolean watched(ProtectionDomain domain, String name) {
        CodeSource source = domain == null ? null : domain.getCodeSource();
        URL location = source == null ? null : source.getLocation();
        if (location == null) {
            return false;
        }
        String at = location.toString();
        if (!at.endsWith("/")) {
            at += "/";
        }
        for (int i = 0; i < dirs.size(); i++) {
            if (at.equals(locations.get(i))) {
                return new File(dirs.get(i), name + ".class").isFile();
            }
        }
        return false;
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
