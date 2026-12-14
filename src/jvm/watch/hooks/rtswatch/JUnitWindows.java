package rtswatch;

import java.util.Optional;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.TestSource;
import org.junit.platform.engine.support.descriptor.ClassSource;
import org.junit.platform.launcher.TestExecutionListener;
import org.junit.platform.launcher.TestIdentifier;

/** Opens a window for each top-level test class. */
public final class JUnitWindows implements TestExecutionListener {
    private String open;

    @Override
    public synchronized void executionStarted(TestIdentifier identifier) {
        String name = topLevelClass(identifier);
        if (name == null) {
            return;
        }
        if (open != null) {
            Recorder.note("! overlap " + open + " " + name);
        }
        open = name;
        Recorder.cut("class " + name);
    }

    @Override
    public synchronized void executionFinished(TestIdentifier identifier, TestExecutionResult result) {
        String name = topLevelClass(identifier);
        if (name == null) {
            return;
        }
        if (name.equals(open)) {
            open = null;
        }
        Recorder.cut("gap");
    }

    private static String topLevelClass(TestIdentifier identifier) {
        Optional<TestSource> source = identifier.getSource();
        if (!identifier.isContainer() || !source.isPresent() || !(source.get() instanceof ClassSource)) {
            return null;
        }
        String name = ((ClassSource) source.get()).getClassName();
        return name.indexOf('$') < 0 ? name : null;
    }
}
