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
   | `slice` | a Spring annotation | the set of annotated main classes, the application's resources |
   | `boot` | `@SpringBootTest` | see [Full-context tests](#full-context-tests) |

5. **Hash the components**:
   - `reach`: the class files reached.
   - `build`: the Gradle build files and `buildSrc`.
   - `spring-config` (slice): the reach of the `@SpringBootConfiguration` Spring finds by
     walking up from the test's package. Nothing references it, so step 3 cannot find it.
   - For tests that read files, and all non-pure tests:
     - `literal-paths`: existing files and directories named by a string constant, plus the
       top-level resource entry holding each.
     - `named-resources`: resources whose file name appears in a string constant.
     - `ambient-resources`: resources nobody names; they belong to every file-reading test.
   - `unbounded`: for tests that can start a process or open a socket, the whole module.
   - `migrations`, `spring-structure`, `app-resources`: as in the table. `app-resources` is
     every main resource, and test resources at the top level or under `META-INF`, where a
     framework finds files by convention.

Running: the stale classes are passed to the real test task as a filter, through a Gradle init
script, so no build file is touched. The filter goes where Gradle puts `--tests`, so it narrows
the task's own set: a smoke task that lists its classes by inclusion never runs a class outside
that list. Gradle reads the filter when the task starts, from a file the `RTS_INCLUDE`
environment variable names, so a new selection does not cost a new configuration of the build.
A class with a passing report is remembered; a failing one is not; one with no report is
dismissed only when Gradle finished normally.

## Full-context tests

A test that starts the whole application can be affected by any class, but it is affected only by
the code it runs and by what the framework does on its own. No bytecode says which code a
request sent into the application ends up running, so these tests are watched, method by method.

### Watching

When a full-context class is stale, the test task runs with a small Java agent (`src/jvm/watch`,
compiled by the project's own Gradle into `build/rts-watch`; nothing compiled is shipped). The
agent makes every method of the module's main classes report its entry. Two listeners cut the
life of each test JVM into windows:

- one window per top-level test class (a JUnit Platform listener), and
- one window per start of an application context (a Spring listener that brings the start
  forward, so that it does not mix with the test's own calls).

A test class thus gets the methods it ran itself, and the starts of the applications it used.
Several classes usually share one start; it is stored once, under the hash of what it ran and
of how its context is set up (its profiles, the names of its property sources and the
properties a test gave it inline), so that two applications set up differently are not taken
for one because they run the same methods to start.

A framework can turn a call down before the method is entered: a request is refused by a check
on who asks, or does not fit what the method takes; a proxy answers from a cache. The test
depends on that method all the same. So two of Spring's own classes report too:

- the one every call through a proxy with something around it goes through
  (`ReflectiveMethodInvocation`): the method counts as entered;
- the one holding the method a web request was mapped to (`HandlerMethod`): the method counts
  as entered, and the test also depends on the classes the method takes and on what those
  hold, since the framework builds them from how they are declared.

If either class is there and cannot be made to report, nothing that JVM recorded is used and
its tests run again every time.

Other test classes can run in the same JVM and need not be watched. Needs JUnit 5 and classes
run one after another within a JVM; a class the listeners cannot tell apart is simply run again
every time. `record` and `seed` never remember a full-context test; only `run` watches it.

### What a full-context class depends on

Observed, from the last green run of this code:

| Component | What | Changes when |
|-----------|------|--------------|
| `executed` | the code and declaration of each method it ran, or a framework was about to call for it | a body it ran, or that method's annotations or signature |
| `classes` | each class it ran a method of or read a field of, and the project classes above them: fields, the declarations of methods visible from outside, what sets the class up, the settings it asks for, and what comes with the class (below). Also the classes a framework fills in without anyone making them, with what their fields hold: those a method a request was mapped to takes, and those a code-less method it called names (what a query returns, what a repository is declared over) | a field, a new or changed public method, a constructor or static initializer and what those call, a class-level annotation, one of its settings, a column of a row a query reads |
| `named` | the declarations of code-less methods the code it ran calls | a query on a repository interface, a client interface method |
| `start-code` | the code the start of its application ran, with the settings of the classes that code is in; not the constructors, static initializers and bean-making methods that only make their object, whatever those take | a configuration class's code, a bean of a library's type, a constructor that registers its object elsewhere; counts for every class using that start |

Derived, for what acts without being run by the test:

| Component | What |
|-----------|------|
| `reach` | the test's own side: test and fixture classes it can reach |
| `declared` | how the main classes its own code names are declared (a class literal, a mocked type) |
| `wiring` | what acts on every test by itself (below) |
| `app-resources` | files the application finds by convention, and the settings no class can be seen asking for |
| `migrations`, `build`, the resource components | as for other kinds |

So the body of a method, a field, a request mapping, an access rule, a query, a signature: each
counts for the tests that ran that code or were turned down in front of it, and for no other.

### What a framework picks up

A class a framework can pick up by itself has an annotation (the compiler's and pure data
annotations aside) or a library type above it. A method it can call by itself has an annotation
that does not act only where the method is called. Most of these still act for some tests only:

| What | Counts for |
|------|------------|
| A bean that only waits to be used: its annotations are plain stereotypes (`@Service`, `@Repository`, `@Component`, `@Controller`) or act where the class is used (transactions, access rules, request mappings, persistence), no library type is above it, and its constructors call no method of another project class | the tests that run its code, and those that run code under a project type it stands under (they may be handed the new bean) |
| A method that only makes a bean (`@Bean`) of a project type, calling no method of another project class | the tests that run code of that type, of the project classes it constructs, or under a project type above those |
| A method called for an object (`@ExceptionHandler`, `@EventListener`, `@TransactionalEventListener`) whose type, named by the annotation or by what the method takes, is the project's | the tests that made such an object, or one of a class below it |
| An annotation the project declares itself | what the annotations it carries count for; with none, it is read by the project's own code where the class or method is used, so it counts like any other part of the declaration |
| A class declared inside a method (anonymous, local) without an annotation | nothing by itself: only the code around it makes one |

The first three also enter the start check below. Everything else is `wiring` and counts for
every full-context test: a configuration class, an advice, an aspect, a class a library finds by
its type, a class with an annotation rts does not know, a bean of a library's type, a handler
for a library's exception, a scheduled method. For a class it is the class-level declaration
that counts, for a method its declaration; on the test side the whole class.

### One test checks that the application still starts

A constructor or an injected field of a class the start touched can stop the application from
starting, which any one test shows. So this is not charged to every test: when the `start-check`
(declarations, constructors and settings of the classes a start ran code of, and the beans,
bean-making methods and methods called for an object of the table above) is one no test has
passed under, a single test using that start is run, with `start-check` as its reason. A test
that is stale anyway does the checking, unless the test class itself changed: it may ask for
another application now. The start of one application keeps being one thing as its code
changes (see "Shared inputs and their check" in [concepts.md](concepts.md)), so this stays one
test per differently set-up application, however many test classes ran again in between.

### Settings by key

`application*.yml`, `.yaml` and `.properties` at the top of a resources directory are taken apart
by key (a file using YAML anchors, aliases, merge keys or tags is not, and counts as a whole). A
key belongs to the classes that are handed it: by `@Value("${key}")` or by a
`@ConfigurationProperties` prefix. It then counts where such a class is used: in `classes` for
the tests that run code of the class or of a class above it, in `start-code` when the start read
it, in `start-check` always. A key counts for every full-context test (`app-resources`) when:

- no class is handed it, or it starts with one of the framework's own words (`spring`,
  `server`, `management`, `logging`, `debug`, `trace`, `info`);
- it is named where its effect cannot be followed: in another annotation, whole, as `${key}`
  or as a prefix and a name (`@ConditionalOnProperty`, a schedule); in a string of the code; in
  any class on the test side;
- another setting's value refers to it, or its name appears in another file the application
  finds by convention (a logging configuration).

### What the watching takes for granted

- A test is affected through code it runs, or that a framework was about to call for it. A
  change that makes a test reach code it did not reach before without touching anything it did
  (a new request mapping that now matches a path the test expected to find nothing at) is
  missed, unless it shows in `wiring` or under a project type the test ran code under.
- What one test leaves behind in the JVM for the next is followed only through class set-up
  (constructors, static initializers and what they call). An object made in one test class and
  handled in another (a failure kept in a field and thrown again) is charged to the first.
- A constructor or a bean-making method run by the start is taken to act on its own object,
  unless its code calls a method of another project class. What it does through a library
  object alone (registering a listener, scheduling a task) is not followed.
- An annotation the project declares, carrying no framework's annotation, is taken to be read
  when the class or method it is on is used. Project code that collects every such method when
  the application starts is not followed.
- Code still running in the background after a test class ended is charged to nobody, or to
  the class that happens to run then.
- A setting handed to a class by key is taken to matter only through that class. A library
  that reads the same key by itself is not seen.
- Calls turned down by something other than Spring's proxies and web mapping, before the
  method is entered, are not seen.

Limits:

- Dependencies invisible to bytecode are covered only by the coarse rules above: a resource whose
  name is computed at run time counts as ambient, and a class loaded by a computed name is missed
  unless the test is `boot`.
- Classes of other modules of the same build are not tracked.
- A `slice` test that runs database migrations (`@DataJpaTest`) is not tied to them.
- Environment variables, the JDK and anything outside the repository are not part of a key.
- Granularity is the top-level test class; one stale method re-runs its class.
