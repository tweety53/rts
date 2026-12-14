//! Driving Gradle: compiling the test classes and running one test task narrowed to a filter.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::windows;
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
/// When the run is watched, the same build also compiles the agent and the listeners from the
/// sources laid out in the module's build directory (see `windows`), and starts the task's JVMs
/// with them. The agent's bytecode library goes into a corner of the agent's jar that only the
/// agent reads, so the tests' own class path stays as it is. Everything the script reads here
/// has the same value in every run, for the configuration cache's sake again.
///
/// `@INCLUDE@` stands for the environment variable below, `@TASK@` and `@WATCH@` for the Gradle
/// properties, `@HOME@` for the directory under `build`, `@LIBRARY@` for the bytecode library.
const INIT_SCRIPT: &str = r#"
gradle.projectsEvaluated {
    def path = gradle.rootProject.providers.gradleProperty('@TASK@').orNull
    if (path == null) return
    def project = gradle.rootProject.findProject(path.substring(0, path.lastIndexOf(':')) ?: ':')
    if (project == null) return
    def watch = null
    if (project.providers.gradleProperty('@WATCH@').orNull != null) {
        project.pluginManager.apply('java-base')
        def home = project.layout.buildDirectory.dir('@HOME@')
        def library = project.configurations.detachedConfiguration(project.dependencies.create('@LIBRARY@'))
        def tests = project.objects.fileCollection()
        def agentClasses = project.tasks.register('rtsWatchAgentClasses', JavaCompile) {
            source = project.fileTree(home.map { it.dir('src/agent') })
            classpath = library
            destinationDirectory = home.map { it.dir('classes/agent') }
        }
        def agent = project.tasks.register('rtsWatchAgent', Jar) {
            archiveFileName = 'rtswatch.jar'
            destinationDirectory = home
            manifest { attributes('Premain-Class': 'rtswatch.Agent') }
            from(agentClasses) { exclude 'rtswatch/impl/**' }
            from(agentClasses) { include 'rtswatch/impl/**'; into 'isolated' }
            from(project.provider { project.zipTree(library.singleFile) }) { include 'org/objectweb/asm/**'; into 'isolated' }
        }
        def hooks = project.tasks.register('rtsWatchHooks', JavaCompile) {
            source = project.fileTree(home.map { it.dir('src/hooks') }).matching {
                exclude { it.name == 'JUnitWindows.java' && !tests.any { jar -> jar.name.startsWith('junit-platform-launcher-') } }
                exclude { it.name == 'SpringWindows.java' && !tests.any { jar -> jar.name.startsWith('spring-test-') } }
            }
            classpath = tests + project.files(agentClasses.flatMap { it.destinationDirectory })
            destinationDirectory = home.map { it.dir('classes/hooks') }
        }
        watch = [home: home.get(), agent: agent, hooks: hooks, tests: tests]
    }
    project.tasks.withType(Test).matching { it.path == path }.configureEach { task ->
        task.filter.failOnNoMatchingTests = false
        task.outputs.upToDateWhen { false }
        task.outputs.cacheIf { false }
        task.doFirst { started ->
            started.setTestNameIncludePatterns(new File(System.getenv('@INCLUDE@')).readLines().findAll { line -> line })
        }
        if (watch == null) return
        watch.tests.from(task.classpath)
        task.dependsOn(watch.agent, watch.hooks)
        task.jvmArgs("-javaagent:${watch.home.file('rtswatch.jar').asFile}=${watch.home.file('options.txt').asFile}")
        task.classpath = task.classpath + project.files(watch.hooks.flatMap { it.destinationDirectory }, watch.home.dir('src/services'))
    }
}
"#;

/// Environment variable naming the file of test-filter patterns.
const INCLUDE_ENV: &str = "RTS_INCLUDE";
/// Gradle property naming the one task the patterns apply to.
const TASK_PROPERTY: &str = "rts.task";
/// Gradle property that is set when the run is watched.
const WATCH_PROPERTY: &str = "rts.watch";
/// The bytecode library the agent rewrites classes with.
const LIBRARY: &str = "org.ow2.asm:asm:9.11.1";

fn init_script() -> String {
    INIT_SCRIPT
        .replace("@INCLUDE@", INCLUDE_ENV)
        .replace("@TASK@", TASK_PROPERTY)
        .replace("@WATCH@", WATCH_PROPERTY)
        .replace("@HOME@", windows::HOME)
        .replace("@LIBRARY@", LIBRARY)
}

/// The arguments that run `task` narrowed to the patterns the environment names.
fn test_args(task: &str, init: &Path, watch: bool) -> Vec<String> {
    let mut args = vec![
        "-I".to_string(),
        init.to_string_lossy().into_owned(),
        task.to_string(),
        format!("-P{TASK_PROPERTY}={task}"),
        "--console=plain".to_string(),
    ];
    if watch {
        args.push(format!("-P{WATCH_PROPERTY}=true"));
    }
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

    /// Runs the task with only the tests matching `filter` (one pattern per line), watched if
    /// asked: `windows::prepare` must have laid out the module's build directory then. Returns
    /// Gradle's exit code.
    pub fn test(&self, task: &str, filter: &str, watch: bool, scratch: &Scratch) -> Result<i32> {
        let include = scratch.write("include.txt", filter)?;
        let init = scratch.write("init.gradle", &init_script())?;
        let args = test_args(task, &init, watch);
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
        let args = test_args(":app:test", Path::new("/t/init.gradle"), true);

        for (property, value) in [(TASK_PROPERTY, ":app:test"), (WATCH_PROPERTY, "true")] {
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

        let plain = test_args(":app:test", Path::new("/i"), false);
        assert!(!plain.iter().any(|a| a.contains(WATCH_PROPERTY)));
    }

    /// The agent and its options are where `windows::prepare` puts them, and nothing the
    /// script reads while Gradle configures the build differs from one run to the next.
    #[test]
    fn a_watched_run_finds_everything_at_fixed_places_in_the_build_directory() {
        let script = init_script();

        assert!(script.contains(&format!("buildDirectory.dir('{}')", windows::HOME)));
        for place in ["src/agent", "src/hooks", "src/services", "options.txt"] {
            assert!(script.contains(place), "{place}");
        }
        assert!(script.contains("org.ow2.asm:asm:"));
        assert_eq!(script.matches("System.getenv").count(), 1);
    }

    /// The selection must not be read while Gradle configures the build, or every new selection
    /// would cost a configuration.
    #[test]
    fn the_selection_is_read_when_the_task_starts() {
        let script = init_script();
        let start = script.find("doFirst").unwrap();

        assert!(script.find("System.getenv").unwrap() > start);
        assert!(
            !test_args(":app:test", Path::new("/i"), false)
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
