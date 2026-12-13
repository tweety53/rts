# The jvm stack

```sh
rts jvm run --root . --module app --task :app:test --state FILE
```

Options: `--root` (where `gradlew` lives), `--module` (the Gradle module directory relative to
it), `--task` (full task path, needed by `run`), `--gradle-arg` (repeatable). Classes are read from
`build/classes/{kotlin,java}/{main,test,testFixtures}`. `record --results` takes a directory of
JUnit XML reports.

For a Kotlin Multiplatform module, `--kotlin-target` names the target whose tests run on a JVM
(`--kotlin-target desktop`). Classes are then read from `build/classes/kotlin/<target>/{main,test}`
and compiled with `<target>TestClasses`. Resources of every source set count (`resources` and
`composeResources` under each `src/*Main` and `src/*Test`), because only the build files say which
source sets feed the target; a class that uses Compose's resource library reads files.

How a key is built:

1. **Parse** every class file's constant pool. It lists each class, descriptor, signature and
   string the class mentions, including class literals used as annotation values.
2. **Link** classes into a graph: an edge for every project class mentioned, and for every string
   constant equal to a project class's dotted name (reflection).
3. **Reach**: for each top-level class of the test source set, collect it, its nested classes and
   everything reachable from them.
4. **Classify** the test class by what its test-side reach is annotated with:

   | Kind | Sign | Extra dependencies |
   |------|------|--------------------|
   | `pure` | none of the below | none |
   | `container` | references Testcontainers | migrations |
   | `slice` | a Spring annotation | the set of annotated main classes |
   | `boot` | `@SpringBootTest` | migrations, and see [Full-context tests](#full-context-tests) |

5. **Hash the components**:
   - `reach`: the class files reached.
   - `build`: the Gradle build files and `buildSrc`.
   - `spring-config` (slice, boot): the reach of the `@SpringBootConfiguration` Spring finds by
     walking up from the test's package. Nothing references it, so step 3 cannot find it.
   - For tests that read files, and all non-pure tests:
     - `literal-paths`: existing files and directories named by a string constant, plus the
       top-level resource entry holding each.
     - `named-resources`: resources whose file name appears in a string constant.
     - `ambient-resources`: resources nobody names; they belong to every file-reading test.
   - `unbounded`: for tests that can start a process or open a socket, the whole module.
   - `migrations`, `spring-structure`: as in the table.

Running: the stale classes are passed to the real test task as a filter, through a Gradle init
script, so no build file is touched. The filter goes where Gradle puts `--tests`, so it narrows
the task's own set: a smoke task that lists its classes by inclusion never runs a class outside
that list. Gradle reads the filter when the task starts, from a file the `RTS_INCLUDE`
environment variable names, so a new selection does not cost a new configuration of the build.
A class with a passing report is remembered; a failing one is not; one with no report is
dismissed only when Gradle finished normally.

## Full-context tests

A test that starts the whole application can be affected by any class, but it is affected only by
the classes its JVM loads and by what a framework reads on its own. So these tests are watched:

- **Running.** They run in a Gradle invocation of their own, after the others, with
  `-Xlog:class+load` on the test JVM (Java 9 or newer). The log names every class the JVM loaded
  and where from. A JVM loads a class once, which is why they cannot share a JVM with other
  tests: a class another test loaded first would be missing from theirs.
- **Observed component** `loaded`: the project classes that JVM loaded, as they are now. The
  full-context classes of one run share a JVM and usually one application, so each is taken to
  depend on everything loaded there.
- **Derived components**, for what can matter without being loaded:
  - `wiring`: every class a framework can pick up by scanning class files, loaded or not. That
    is a class with an annotation (the compiler's own aside; on test classes, a test
    framework's aside), or with a library type above it (a Spring Data repository, a Flyway
    migration).
  - `app-resources`: every main resource, and test resources at the top level or under
    `META-INF`, where a framework finds files by convention.
  - `migrations`, `spring-config`, `reach` and the resource components, as for other kinds.

An edit to a class that was not loaded and is not part of the wiring leaves these tests alone.
`record` and `seed` never remember a full-context test; only `run` watches it.

Limits:

- Dependencies invisible to bytecode are covered only by the coarse rules above: a resource whose
  name is computed at run time counts as ambient, and a class loaded by a computed name is missed
  unless the test is `boot`.
- A full-context test misses a change to a class file that something reads as data without the
  JVM loading it, when the class is not part of the wiring.
- Classes of other modules of the same build are not tracked.
- A `slice` test that runs database migrations (`@DataJpaTest`) is not tied to them.
- Environment variables, the JDK and anything outside the repository are not part of a key.
- Granularity is the top-level test class; one stale method re-runs its class.
