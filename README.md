# rts

Regression test selection: runs only the tests whose inputs changed, so an agent's verify loop stays short.

Every test unit gets a key: a hash of everything that can change its outcome. A unit runs again
only when its current key has no remembered green result.

The work is split in two. Each language stack decides what a unit is and what it depends on, and
knows how to build and run it. Everything else is shared and identical for every stack: the
commands, the state file and the output.

| Stack | Unit | Dependencies from | Runs with |
|-------|------|-------------------|-----------|
| `jvm` | top-level test class | compiled bytecode | a Gradle test task |
| `go` | package with tests | `go list`, plus what each run is seen to touch | `go test` |

## Use

```sh
cargo install --path .

# build, select, run only the stale units, record the green ones
rts jvm run --root . --module src/app --task :app:smokeTest --state ~/.cache/rts/myrepo.json
```

`run` exits with the build or test tool's exit code, or 0 without starting the tests when nothing
is stale. The first run has no state, so it runs everything.

The form is always `rts <stack> <command>`. The stack's options say where the project is; the
commands are the same everywhere:

| Command | Does |
|---------|------|
| `run` | the whole loop |
| `select [--out FILE] [--explain]` | prints the stale units and why; `--out` writes them as the stack's own test filter |
| `record --results PATH [--selected FILE] [--complete] [--since SECONDS]` | remembers the results of a run you started yourself |
| `seed` | declares every unit up to date without running it |
| `analyze [--units]` | shows how the units are classified |

Shared options: `--state FILE` (required except for `analyze`) and `--scope TEXT`, which keeps
test tasks apart and defaults to the stack's own (for `jvm`, the `--task`).

## Output

One JSON object per step, with the same fields for every stack. `run` prefixes its two lines with
`rts: ` because the build tool's output shares the stream.

```json
{"stack":"jvm","units":849,"stale":203,"expected_to_run":41,"kinds":{"boot":9,"pure":30,"slice":2},"reasons":{"boot:loaded":9,"pure:reach":28,"pure:new":1,"pure:unbounded":1,"slice:reach":2}}
{"stack":"jvm","green":40,"failing":["com.acme.FooTest"],"absent":0,"no_result":162,"seconds":34.5,"exit":1}
```

- `stale`: units with no remembered result for their current key.
- `expected_to_run`: stale units minus those that produced no result last time (helpers, tests
  the task excludes). `kinds` and `reasons` count these.
- `reasons`: `<kind>:<components that changed>`, or `new`.
- `absent`: asked to run in a completed run and produced no result; not asked again until they
  change. `no_result`: the same in a run that did not complete; still stale.

## State

One JSON file, the same shape for every stack: scope, then unit, then the keys it is known under
(at most 64, each `green`, `absent` or `seed`) and the component hashes behind the latest key.
Keys are content hashes over paths relative to the repository, so every worktree can share one
file. The stack's name and rules version are part of each key.

A stack that learns inputs by running (see below) also keeps, per unit, the list of inputs the
last green runs used: one list for each of the last four versions of the unit's code.

## Derived and observed inputs

A stack can find a unit's inputs in two ways, and may use both:

- **Derived**, without running anything: `Analysis::components`. The jvm stack works this way
  for every test class but those that start the whole application.
- **Observed**, by watching the unit run: the stack returns what each unit used with its result,
  and `Analysis::observed` hashes the current values of those inputs. A unit is then up to date
  when its derived components are unchanged and everything it used last time still has the
  same value. Code that has never been watched always runs. The go stack works this way for
  every package, the jvm stack for full-context test classes.

`Analysis::observes` says per unit which of the two applies. An observed unit is remembered only
by `run`: `record` cannot know what it used, and `seed` leaves it out.

Observation is sound for the same reason as in any build cache: with the code and every input
read so far unchanged, the unit reads the same next input.

## Adding a stack

A stack is one module under `src/` plus one variant of `StackCommand` in `src/main.rs`. It
implements the two traits in `src/stack.rs`:

- `Analysis`: the units, a kind label for each, and its components (named hashes). The names
  become the reasons in the output, so they should say what changed. A stack that observes also
  implements `observes` and `observed`.
- `Stack`: `prepare` (build), `analyze`, `execute` (run exactly these units and return their
  results, with what the observed ones used), `read_results`, and `filter_lines`.

Selection, recording, the loop and the output need no change; `src/engine.rs` tests them against
an in-memory stack.

## The go stack

```sh
rts go run --root . --module stats --go-arg=-short --prepare "make -s web-dist" --state FILE
```

Options: `--root` (repository root), `--module` (directory of `go.mod` relative to it), `--go-arg`
(an argument for `go test`, repeatable; the arguments are also the default scope), `--prepare` (a
shell command run in the module directory before analysis, for files the packages embed).

Only `run` records: a result is worth remembering only together with what the package touched.
`select` and `analyze` work as everywhere; `record` and `seed` refuse.

How a package is judged:

1. **Derived components**, from `go list`:
   - `module`: `go.mod`, `go.sum`, workspace and vendor files, the toolchain version, the target
     platform and `GOFLAGS`.
   - `package`: the files compiled into the package, embedded files included.
   - `tests`: its test files.
   - `deps`: the code of the module packages it links, directly or not.
2. **Watching the run.** Stale packages run through
   `go test -count=1 -p=1 -exec "rts go-test-exec …"`, which watches each test binary two ways:
   - **Its own log.** The binary is started with `-test.testlogfile`, the access log Go's own
     test cache uses. It names every environment variable the tests read and every path they
     looked at, opened or started.
   - **Access times, for the programs it starts.** That log stops at the test binary. So the
     files under the repository root are marked unread before the binary starts and checked
     when it ends (`src/watch.rs`). Whatever was read in between, by any process, counts:
     `git`, a shell script, a compiler.

   Each thing seen becomes one input:

   | Input | Compared by |
   |-------|-------------|
   | `env NAME` | the variable's value |
   | `file PATH` | a file's content, a directory's entry names |
   | `stat PATH` | whether it exists, file or directory, a file's size |
   | `run PATH` | the program's content, and see below |
   | `index` | git's list of tracked files was read; see below |

   Paths inside the repository are kept relative to its root. Paths outside it count too when
   the test binary itself touched them.
3. **Observed components**: `inputs` (files and paths) and `environment`, and for a package
   that started a program:
   - `programs`: the programs themselves.
   - `tree`: which files the repository has, whatever is in them. A started program can look
     for a file without reading it, and that leaves no trace.
   - `repository`, instead of `tree`: every file's content. It applies when something read
     git's index of this checkout (`git status`, `git ls-files`: the answer depends on every
     tracked file), or when access times do not work here.

Left out on purpose: temporary directories (nothing there outlives a run), reads inside the Go
installation, module cache and build cache (the `module` component pins them), git's own
directory, and `PWD`, `TMPDIR` and `GOTMPDIR` (they name a place, not content).

Why not Go's own test cache: it keeps the same log, but skips every path outside the module,
compares files by modification time, so a fresh checkout misses, and treats a started program as
an ordinary file. A test that checks files elsewhere in the repository is served a stale pass.

Side effects of watching:

- Packages run one at a time (`-p=1`), or a read could not be told to belong to one of them.
- Every file and directory under the root gets its access time set to a fixed old mark. That
  also changes its inode change time, so git re-reads the files once on its next `status`.
- Two runs in one checkout wait for each other.

Limits:

- A started program that only asks for a file's size or times, without reading it, is not seen.
- A started program's reads outside the repository are not seen (its own configuration, say).
- A package whose tests ask git for the state of the real checkout re-runs on every change.
- Reads by unrelated programs while a package runs are counted as its own. That only causes
  extra runs.
- Databases and network services are not inputs.
- Reads by the test binary that bypass Go's `os` package (cgo, raw system calls) are not in its
  log; inside the repository the access times still show them.
- Granularity is the package; one stale test re-runs its package.

## The jvm stack

Options: `--root` (where `gradlew` lives), `--module` (the Gradle module directory relative to
it), `--task` (full task path, needed by `run`), `--gradle-arg` (repeatable). Classes are read from
`build/classes/{kotlin,java}/{main,test,testFixtures}`. `record --results` takes a directory of
JUnit XML reports. Selection takes about half a second on a module with 2,900 main and 850 test
classes.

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
   | `boot` | `@SpringBootTest` | migrations, and see "Full-context tests" below |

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

### Full-context tests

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
