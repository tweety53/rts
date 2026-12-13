//! Driving Gradle: compiling the test classes and running one test task narrowed to a filter.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::scratch::Scratch;

/// Narrows one test task to the patterns in a file, without touching the project's build files.
/// A filter that matches nothing must not fail the build: stale helper classes match no test.
///
/// The patterns go where Gradle puts `--tests`, which a test must match besides the task's own
/// filter: a task that names its set by inclusion, as a smoke task may, keeps that set.
///
/// The patterns are read when the task starts, from a file an environment variable names, and
/// not while Gradle configures the build: what Gradle reads then becomes an input of its
/// configuration cache, and every new selection would configure the build again.
///
/// The task's JVMs also get one extra argument when asked: that is how a run is watched.
///
/// `@INCLUDE@` stands for the environment variable below, `@TASK@` and `@JVM_ARG@` for the Gradle
/// properties.
const INIT_SCRIPT: &str = r#"
gradle.projectsEvaluated {
    gradle.rootProject.allprojects { project ->
        project.tasks.withType(Test).configureEach { task ->
            if (task.path != project.providers.gradleProperty('@TASK@').orNull) return
            task.filter.failOnNoMatchingTests = false
            task.outputs.upToDateWhen { false }
            task.outputs.cacheIf { false }
            def jvmArg = project.providers.gradleProperty('@JVM_ARG@').orNull
            if (jvmArg != null) task.jvmArgs(jvmArg)
            task.doFirst { started ->
                started.setTestNameIncludePatterns(new File(System.getenv('@INCLUDE@')).readLines().findAll { line -> line })
            }
        }
    }
}
"#;

/// Environment variable naming the file of test-filter patterns.
const INCLUDE_ENV: &str = "RTS_INCLUDE";
/// Gradle property naming the one task the patterns apply to.
const TASK_PROPERTY: &str = "rts.task";
/// Gradle property holding one more argument for the task's JVMs.
const JVM_ARG_PROPERTY: &str = "rts.jvmArg";

fn init_script() -> String {
    INIT_SCRIPT
        .replace("@INCLUDE@", INCLUDE_ENV)
        .replace("@TASK@", TASK_PROPERTY)
        .replace("@JVM_ARG@", JVM_ARG_PROPERTY)
}

/// The arguments that run `task` narrowed to the patterns the environment names.
fn test_args(task: &str, init: &Path, jvm_arg: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "-I".to_string(),
        init.to_string_lossy().into_owned(),
        task.to_string(),
        format!("-P{TASK_PROPERTY}={task}"),
        "--console=plain".to_string(),
    ];
    args.extend(jvm_arg.map(|arg| format!("-P{JVM_ARG_PROPERTY}={arg}")));
    args
}

pub struct Gradle<'a> {
    /// Repository root, where the wrapper lives.
    pub root: &'a Path,
    /// Arguments added to every invocation.
    pub extra_args: &'a [String],
}

impl Gradle<'_> {
    /// Compiles the main and test classes of the task's project, for one Kotlin Multiplatform
    /// target if given. Returns Gradle's exit code.
    pub fn compile(&self, task: &str, target: Option<&str>) -> Result<i32> {
        let (project, _) = split_task(task)?;
        self.invoke(
            &[&compile_task(project, target), "--console=plain", "-q"],
            None,
        )
    }

    /// Runs the task with only the tests matching `filter` (one pattern per line), its JVMs
    /// started with `jvm_arg` too. Returns Gradle's exit code.
    pub fn test(
        &self,
        task: &str,
        filter: &str,
        jvm_arg: Option<&str>,
        scratch: &Scratch,
    ) -> Result<i32> {
        let include = scratch.write("include.txt", filter)?;
        let init = scratch.write("init.gradle", &init_script())?;
        let args = test_args(task, &init, jvm_arg);
        self.invoke(
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
            Some(&include),
        )
    }

    /// Runs the wrapper, naming `include` in the environment when there is one.
    fn invoke(&self, args: &[&str], include: Option<&Path>) -> Result<i32> {
        let gradlew = self.root.join("gradlew");
        if !gradlew.is_file() {
            bail!("no Gradle wrapper at {}", gradlew.display());
        }
        let mut command = Command::new(&gradlew);
        command
            .current_dir(self.root)
            .args(args)
            .args(self.extra_args);
        if let Some(include) = include {
            command.env(INCLUDE_ENV, include);
        }
        let status = command
            .status()
            .with_context(|| format!("starting {}", gradlew.display()))?;
        Ok(status.code().unwrap_or(1))
    }
}

/// The task that compiles a project's tests: `testClasses`, or `<target>TestClasses` in a
/// multiplatform module.
fn compile_task(project: &str, target: Option<&str>) -> String {
    match target {
        Some(target) => format!("{project}:{target}TestClasses"),
        None => format!("{project}:testClasses"),
    }
}

/// Splits a full task path such as `:app:smokeTest` into its project path and task name.
pub fn split_task(task: &str) -> Result<(&str, &str)> {
    match task.rsplit_once(':') {
        Some((project, name)) if task.starts_with(':') && !name.is_empty() => Ok((project, name)),
        _ => bail!("--task must be a full task path such as :app:smokeTest, got {task:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_init_script_reads_what_the_command_line_and_the_environment_set() {
        let script = init_script();
        let args = test_args(":app:test", Path::new("/t/init.gradle"), Some("-Xlog:x"));

        for (property, value) in [(TASK_PROPERTY, ":app:test"), (JVM_ARG_PROPERTY, "-Xlog:x")] {
            assert!(
                script.contains(&format!("gradleProperty('{property}')")),
                "{property}"
            );
            assert!(
                args.contains(&format!("-P{property}={value}")),
                "{property}"
            );
        }
        assert!(script.contains(&format!("System.getenv('{INCLUDE_ENV}')")));
        assert!(!script.contains('@'));

        let plain = test_args(":app:test", Path::new("/i"), None);
        assert!(!plain.iter().any(|a| a.contains(JVM_ARG_PROPERTY)));
    }

    /// The selection must not be read while Gradle configures the build, or every new selection
    /// would cost a configuration.
    #[test]
    fn the_selection_is_read_when_the_task_starts() {
        let script = init_script();
        let start = script.find("doFirst").unwrap();

        assert!(script.find("System.getenv").unwrap() > start);
        assert!(
            !test_args(":app:test", Path::new("/i"), None)
                .iter()
                .any(|a| a.contains("include"))
        );
    }

    #[test]
    fn the_compile_task_follows_the_kind_of_module() {
        assert_eq!(compile_task(":app", None), ":app:testClasses");
        assert_eq!(
            compile_task(":shared", Some("desktop")),
            ":shared:desktopTestClasses"
        );
    }

    #[test]
    fn a_task_path_splits_into_project_and_name() {
        assert_eq!(split_task(":app:smokeTest").unwrap(), (":app", "smokeTest"));
        assert_eq!(split_task(":test").unwrap(), ("", "test"));
        assert!(split_task("smokeTest").is_err());
        assert!(split_task(":app:").is_err());
    }
}
