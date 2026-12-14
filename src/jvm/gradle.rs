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

/// Writes down what the build gives one test task besides the module's own classes and
/// resources, which are read directly: the libraries on its class path, the classes of other
/// modules, how its JVMs are started, what it includes. A change to a build file matters to a
/// test only through these, or through what the compilers and the resource copying produce.
///
/// What the task is told is read while Gradle configures the build, the files on its class
/// path when `rtsTaskInputs` runs, so that what they depend on is built first. Paths are
/// written from the root, the Gradle home or the user's home, so that the lines are the same
/// in every worktree. A file of the Gradle cache has its checksum in its path; any other file
/// outside the repository goes by its size and time.
///
/// A resource the build rewrites on its way to the class path (a version stamped into a file)
/// shows as the lines the copy has and the source has not.
///
/// `@INPUTS@` stands for the Gradle property below, `@TOLD@` for the file's place under `build`.
const INPUTS_SCRIPT: &str = r#"
gradle.projectsEvaluated {
    def path = gradle.rootProject.providers.gradleProperty('@INPUTS@').orNull
    if (path == null) return
    def project = gradle.rootProject.findProject(path.substring(0, path.lastIndexOf(':')) ?: ':')
    if (project == null) return
    def name = path.substring(path.lastIndexOf(':') + 1)
    def test = project.tasks.withType(Test).findByName(name)
    def out = project.layout.buildDirectory.file('@TOLD@'.replace('NAME', name))
    def module = project.projectDir.path
    def root = project.rootDir.path
    def places = [[root, '<root>'], [gradle.gradleUserHomeDir.path, '<gradle>'], [System.getProperty('user.home'), '<home>']]
    def classpath = test == null ? project.files() : test.classpath
    def told = project.provider {
        def lines = []
        if (test == null) return lines
        lines << 'gradle ' + gradle.gradleVersion
        def launcher = test.javaLauncher.orNull
        lines << 'java ' + (launcher == null ? '' : launcher.metadata.javaRuntimeVersion + ' ' + launcher.metadata.vendor)
        test.allJvmArgs.each { lines << 'jvm ' + it }
        def inherited = new ProcessBuilder().environment()
        test.environment.findAll { k, v -> inherited[k] != String.valueOf(v) }.sort().each { k, v -> lines << 'env ' + k + '=' + v }
        lines << 'dir ' + test.workingDir.path
        lines << 'fork ' + test.forkEvery
        test.includes.sort().each { lines << 'include ' + it }
        test.excludes.sort().each { lines << 'exclude ' + it }
        test.filter.includePatterns.sort().each { lines << 'filter+ ' + it }
        test.filter.excludePatterns.sort().each { lines << 'filter- ' + it }
        def options = test.options
        lines << 'framework ' + options.class.name
        ['includeTags', 'excludeTags', 'includeEngines', 'excludeEngines', 'includeGroups', 'excludeGroups', 'includeCategories', 'excludeCategories'].each { property ->
            if (options.hasProperty(property)) options[property].sort().each { lines << property + ' ' + it }
        }
        test.testClassesDirs.files.each { lines << 'classes ' + it.path }
        lines
    }
    project.tasks.register('rtsTaskInputs') {
        inputs.files(classpath)
        outputs.upToDateWhen { false }
        doLast {
            def digest = { List<File> files, File base ->
                def sum = java.security.MessageDigest.getInstance('SHA-256')
                files.sort { it.path }.each { file ->
                    sum.update((base == null ? file.name : file.path.substring(base.path.length())).getBytes('UTF-8'))
                    sum.update(file.bytes)
                }
                sum.digest().encodeHex().toString().substring(0, 32)
            }
            def under = { String at, String dir -> at == dir || at.startsWith(dir + File.separator) }
            def lines = new ArrayList(told.get())
            if (lines.empty) {
                out.get().asFile.delete()
                return
            }
            classpath.files.each { File entry ->
                def at = entry.path
                if (under(at, module)) {
                    def within = at.substring(module.length())
                    lines << 'own ' + within
                    if (!entry.directory || !(within ==~ /.build.(resources|processedResources)..*/)) return
                    entry.eachFileRecurse(groovy.io.FileType.FILES) { File copy ->
                        def rel = copy.path.substring(at.length() + 1)
                        def sources = (new File(module, 'src').listFiles() ?: []).collect { new File(it, 'resources' + File.separator + rel) }.findAll { it.file }
                        if (sources.empty || sources.any { Arrays.equals(it.bytes, copy.bytes) }) return
                        def known = sources.collectMany { it.readLines('UTF-8') } as Set
                        def added = copy.readLines('UTF-8').findAll { !known.contains(it) }
                        lines << 'rewritten ' + within + File.separator + rel + ' ' + added.join('\n').digest('SHA-256').substring(0, 32)
                    }
                } else if (under(at, root)) {
                    def files = []
                    if (entry.directory) entry.eachFileRecurse(groovy.io.FileType.FILES) { files << it } else if (entry.file) files << entry
                    lines << 'near ' + at + ' ' + digest(files, entry.directory ? entry : null)
                } else {
                    def fixed = at.contains('/caches/modules-') || at.contains('/caches/transforms-') || at.contains('/caches/jars-')
                    lines << 'far ' + at + ' ' + entry.length() + (fixed ? '' : ' ' + entry.lastModified())
                }
            }
            def text = lines.collect { line -> places.inject(line) { now, place -> now.replace(place[0], place[1]) } }.join('\n') + '\n'
            out.get().asFile.parentFile.mkdirs()
            out.get().asFile.setText(text, 'UTF-8')
        }
    }
}
"#;

/// Environment variable naming the file of test-filter patterns.
const INCLUDE_ENV: &str = "RTS_INCLUDE";
/// Gradle property naming the one task the patterns apply to.
const TASK_PROPERTY: &str = "rts.task";
/// Gradle property that is set when the run is watched.
const WATCH_PROPERTY: &str = "rts.watch";
/// Gradle property naming the task whose inputs `rtsTaskInputs` writes down.
const INPUTS_PROPERTY: &str = "rts.inputs";
/// Where that file goes under a module's `build`, `NAME` standing for the task's name.
pub const TOLD: &str = "rts/inputs-NAME.txt";
/// The bytecode library the agent rewrites classes with.
const LIBRARY: &str = "org.ow2.asm:asm:9.11.1";

fn inputs_script() -> String {
    INPUTS_SCRIPT
        .replace("@INPUTS@", INPUTS_PROPERTY)
        .replace("@TOLD@", TOLD)
}

/// The arguments that compile a project's tests and write down what `task` is given.
fn prepare_args(task: &str, project: &str, target: Option<&str>, init: &Path) -> Vec<String> {
    vec![
        "-I".to_string(),
        init.to_string_lossy().into_owned(),
        compile_task(project, target),
        format!("{project}:rtsTaskInputs"),
        format!("-P{INPUTS_PROPERTY}={task}"),
        "--console=plain".to_string(),
        "-q".to_string(),
    ]
}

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
    /// target if given, and writes down what the build gives the task (see `INPUTS_SCRIPT`).
    /// Returns Gradle's exit code.
    pub fn compile(&self, task: &str, target: Option<&str>, scratch: &Scratch) -> Result<i32> {
        let (project, _) = split_task(task)?;
        let init = scratch.write("inputs.gradle", &inputs_script())?;
        let args = prepare_args(task, project, target, &init);
        self.invoke(&args.iter().map(String::as_str).collect::<Vec<_>>(), None)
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
    fn preparing_also_writes_down_what_the_task_is_given() {
        let script = inputs_script();
        let args = prepare_args(
            ":app:smokeTest",
            ":app",
            None,
            Path::new("/t/inputs.gradle"),
        );

        assert!(script.contains(&format!("gradleProperty('{INPUTS_PROPERTY}')")));
        assert!(args.contains(&format!("-P{INPUTS_PROPERTY}=:app:smokeTest")));
        assert!(args.contains(&":app:testClasses".to_string()));
        assert!(args.contains(&":app:rtsTaskInputs".to_string()));
        assert!(script.contains("rts/inputs-NAME.txt"));
        assert!(!script.contains('@'));
        // Reading the environment as a whole while Gradle configures the build would make
        // every changed variable a reason to configure it again.
        assert!(!script.contains("System.getenv"));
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
