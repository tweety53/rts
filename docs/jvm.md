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
3. **Reach**: for each top-level class of the test source set that runs tests, collect it, its
   nested classes and everything reachable from them. A class runs tests when it is concrete and
   it, a nested class, or a project superclass declares a JUnit test method (`@Test`,
   `@ParameterizedTest`, `@RepeatedTest`, `@TestFactory`, `@TestTemplate`, JUnit 4's `@Test`), or
   it holds a `@Nested` class. Abstract bases and helpers are not units; they stay in the graph,
   so their users still go stale when they change.
4. **Classify** the test class by what its test-side reach is annotated with:

   | Kind | Sign | Extra dependencies |
   |------|------|--------------------|
   | `pure` | none of the below | none |
   | `container` | references Testcontainers | the migrations its SQL can be touched by (see [Migrations](#migrations)) |
   | `slice` | a Spring annotation | the set of annotated main classes, the application's resources |
   | `boot` | `@SpringBootTest` | see [Full-context tests](#full-context-tests) |

5. **Hash the components**:
   - `reach`: the class files reached.
   - `build`: what the build gives the test task (see [The build](#the-build)).
   - `selection`: the task's own test-name patterns that can match the class.
   - `spring-config` (slice): the reach of the `@SpringBootConfiguration` Spring finds by
     walking up from the test's package. Nothing references it, so step 3 cannot find it.
   - For tests that read files, and all non-pure tests:
     - `literal-paths`: existing files and directories named by a string constant, plus the
       top-level resource entry holding each. A directory of migrations named the way a
       migration tool is told where to look (`filesystem:…/db/migration`) is left to
       `migrations` where the test's SQL is watched.
     - `named-resources`: resources whose file name appears in a string constant.
     - `ambient-resources`: resources nobody names; they belong to every file-reading test.
   - `unbounded`: for tests that can start a process or open a socket, the whole module.
   - `spring-structure`, `app-resources`: as in the table. `app-resources` is every main
     resource, and test resources at the top level or under `META-INF`, where a framework
     finds files by convention.

Running: the stale classes are passed to the real test task as a filter, through a Gradle init
script, so no build file is touched. The filter goes where Gradle puts `--tests`, so it narrows
the task's own set: a smoke task that lists its classes by inclusion never runs a class outside
that list. Gradle reads the filter when the task starts, from a file the `RTS_INCLUDE`
environment variable names, so a new selection does not cost a new configuration of the build.
A class with a passing report is remembered; a failing one is not; one with no report is
dismissed only when Gradle finished normally.

## The build

A build file matters to a test through what the build gives the test task, so that is what
`build` holds. Before each run, in the same Gradle invocation that compiles, an init script has
Gradle write it down (`build/rts/inputs-<task>.txt`):

- the Gradle version, the Java the tests run on, the JVM arguments, the system properties and
  the environment variables the task sets, its working directory and fork settings, the test
  framework and its tag filters;
- every entry of the test class path: a library by its path in Gradle's cache and its size,
  the output of another module of the build by its content;
- the module's own resources where the build rewrote them on the way (a filtered file).

The task's test-name patterns are told apart per class (`selection`): a task that lists its
classes one by one gets a new line with every new test class, and that line is nobody else's.

So an edit to a build script that changes none of this re-runs nothing: a new lint task, a
reordered block, a plugin for another module. The file is used only while the build files are
the ones it was written from; `select` after an edit, before the next `run`, falls back to the
build files themselves (the root and module build scripts, `gradle.properties`, everything
under `gradle/`, `buildSrc`).

Taken for granted: build logic that acts while the test task runs without being one of the
task's settings (a `doFirst` block, a finalizer, a listener) is not seen.

## Migrations

Which migrations (`db/migration` under a resources directory) can matter to a test is told
from the names in the SQL it sends. `boot` and `container` tests are watched for that: every
class of a JDBC driver, pool or wrapper that is handed a statement reports it, and the names
in it are kept per test class: every word, with the words a dot joins it to. A name in a
statement that can change or remove rows is marked as such, and so is one that only stands
inside quoted text.

Every `.sql` migration is read for the objects it changes and for how objects hang together:

| A migration that | counts for the tests whose SQL |
|------------------|-------------------------------|
| creates, alters, drops, indexes or writes rows of a table | names the table |
| does so to a table another table refers to, other than by only adding to it | names the referring table, or one referring to that through tables that hold rows |
| does so to a table that refers to another and holds rows, other than by only adding to it | changes or removes rows of the table referred to, or of one it refers to in turn |
| defines a view, a function, a rule or a policy, or a trigger calling a function | names the view, or the table the trigger, rule or policy is on; everything such code names is then reached as well |
| creates, drops or renames a table | asks which tables there are (`pg_tables`, `information_schema.tables`) |
| cannot be followed: dynamic SQL in a block, a call, a statement of no known kind, a file that is not SQL | all of them |

Rows hang together only where there are rows. A table holds rows once the migrations have run
when one of them puts rows into it (`INSERT`, `COPY`, `MERGE`, `CREATE TABLE … AS`), or into a
table whose triggers and rules work with it. Any other table holds only what a test puts
there, and that test names it. Where a migration may put rows somewhere unseen (a query at the
top of a script, a block that calls code or puts together an `INSERT`), every table counts as
holding rows.

Only adding to a table is adding a column that binds nothing (no key, no reference, no
check), an index, a comment or a right: nothing that was there relied on it, so it counts for
the SQL that names the table and for no other.

A test's SQL counts for every migration when:

- it asks the database what it holds: a catalog of PostgreSQL or SQLite, the information
  schema (but for which tables there are), JDBC metadata that answers in rows, `SHOW`,
  `DESCRIBE`, `PRAGMA`;
- it reads a migration tool's own table (`flyway_schema_history`, `databasechangelog`);
- no statement was seen in its JVM at all, or the JVM loaded a way to a database that does
  not go through JDBC (R2DBC, the Vert.x SQL client).

What tells of the server and its sessions (`pg_stat_activity`, `pg_locks`, `pg_database`) is
no such question. A catalog's name inside quoted text is not one either: there it is a value.

Left out of a test's names:

- what a migration tool sends (Flyway, Liquibase): it is the migrations;
- what a driver sends by itself;
- a `TRUNCATE … CASCADE`, which leaves its tables empty however they are made.

Two things are checked once and not per test. Whether the migrations still apply shows
wherever one test has them applied. Whether a library can work with the database shows
wherever it asks about it by itself, with no code of the project among its callers (a class
loaded from under the project's directory, its own archives included): an ORM comparing its
classes with the tables when the application starts. All test classes one of
the two happened for, in their own code or in the start of an application they used, share
that: after a change to any migration one of them is run, with `migrations-apply` as its
reason.

A `container` test is watched for its SQL alone; its code is followed through the bytecode as
before. Where it names the directory of migrations for a migration tool
(`filesystem:src/main/resources/db/migration`, `classpath:db/migration`) and the tool is seen
running, the directory counts through the names; where the tool is not seen, as a whole.

Taken for granted:

- A statement is affected by a migration only through the objects it names and those hanging
  together with them as in the table. A trigger fired by truncating is not followed.
- The database a test works with holds the rows the migrations put there and the rows the
  test puts there itself. Rows left by something else (another test class, a database kept
  between runs) are not followed.
- The names are whole words of the statement, case ignored. An object the SQL names only in
  pieces it puts together inside the database (`'us' || 'ers'`) is not seen.
- A table changed only through its key being changed in a table it refers to
  (`ON UPDATE CASCADE`) counts as changed by SQL that changes the table referred to: any
  `UPDATE` counts as possibly changing the key.
- What a library reads of the catalog by itself decides whether it works with the database,
  and nothing a test could tell apart beyond that.
- Code of the project is told from a library's by where its class was loaded from: a
  directory for the project, an archive for a library.

An application that reads the migration tool's table when it starts (to stamp a cache with
the latest version, say) makes every test using that start depend on every migration: the
answer changes with each of them.

## Full-context tests

A test that starts the whole application can be affected by any class, but it is affected only by
the code it runs and by what the framework does on its own. No bytecode says which code a
request sent into the application ends up running, so these tests are watched, method by method.

### Watching

When a full-context class is stale, the test task runs with a small Java agent (`src/jvm/watch`,
compiled by the project's own Gradle into `build/rts-watch`; nothing compiled is shipped). The
agent makes every method of the module's main classes report its entry, whether the task
loads them from the class directories or from an archive the build made of them. Two
listeners cut the life of each test JVM into windows:

- one window per top-level test class (a JUnit Platform listener), and
- one window per start of an application context (a Spring listener that brings the start
  forward, so that it does not mix with the test's own calls).

A test class thus gets the methods it ran itself, and the starts of the applications it used.
Several classes usually share one start; it is stored once, under the hash of what it ran and
of how its context is set up (its profiles, the names of its property sources and the
properties a test gave it inline), so that two applications set up differently are not taken
for one because they run the same methods to start. A full-context class for which no
method of the project was seen running, in its own window or in a start, is not remembered:
the watching did not reach the project's classes.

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
every time. `record` and `seed` never remember a watched test (`boot`, or `container` for its
SQL); only `run` watches.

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
| `app-resources` | files the application finds by convention, other than the settings files taken apart by key |
| `build`, the resource components | as for other kinds |

`migrations` is observed too: see [Migrations](#migrations). So is `settings`: the settings no
class can be seen asking for, from the files the test's applications read (see
[Settings by key](#settings-by-key)).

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
it, in `start-check` always. A key counts for every full-context test reading its file
(`settings`) when:

- no class is handed it, or it starts with one of the framework's own words (`spring`,
  `server`, `management`, `logging`, `debug`, `trace`, `info`);
- it is named where its effect cannot be followed: in another annotation, whole, as `${key}`
  or as a prefix and a name (`@ConditionalOnProperty`, a schedule); in a string of the code; in
  any class on the test side;
- another setting's value refers to it, or its name appears in another file the application
  finds by convention (a logging configuration).

A file for one profile (`application-local.yml`) is read where that profile is on. Each start
tells which profiles are on in it, so the settings of such a file that count for every test
count for the tests whose applications had the profile on, and for no test when it is on in
none of them. A file something reads by its name (a string in a class, a value in another
settings file) counts everywhere. The keys handed to a class are not told apart this way: they
count where the class is used, whatever file they are in.

### What stays with every full-context test

Some things act on a started application as a whole, and no run shows which tests they
reached:

- `wiring` (see [What a framework picks up](#what-a-framework-picks-up)): how a
  configuration class, an advice, an aspect, a class a library finds by its type or a class
  with an annotation rts does not know is declared, and the declaration of a method a
  framework calls by itself for something that is not the project's (a bean of a library's
  type, a handler for a library's exception, a scheduled method);
- a setting no class is handed, or one of the framework's own (`spring.…`, `server.…`), for
  the tests whose applications read its file;
- a file the application finds by convention that is not a settings file (a logging
  configuration, a `META-INF` entry).

The code of such classes and methods is another matter: it counts for the tests that ran it,
like any other.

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
- Classes of other modules of the same build count as a whole, through the test class path.
- A `slice` test that runs database migrations (`@DataJpaTest`) is not tied to them.
- Environment variables the build does not set, and anything outside the repository that is
  not on the test class path, are not part of a key.
- Granularity is the top-level test class; one stale method re-runs its class.

## A backend driven from outside

```sh
rts backend record --windows RUN1 --windows RUN2 --classes build/classes/kotlin/main \
  --migrations src/main/resources/db/migration --out observed.json
rts backend select --observed observed.json --classes build/classes/kotlin/main \
  --migrations src/main/resources/db/migration --graph rts/graph.json
```

Tests that drive a running server from outside (Playwright, through the gateway) are watched on
the server itself. The same agent is started with the server, through the JVM's own options and
nothing of the project:

```sh
JAVA_TOOL_OPTIONS="-javaagent:/path/rtswatch.jar=/path/options.txt" ./gradlew devStart ...
```

`options.txt` holds `out=` (where the windows go), `root=` (the project), a `dir=` per directory
of compiled main classes, and `requests=x-rts-test`: the header each request names its test in
(`encodeURIComponent` of the test's id, `<spec>::<title path>`). The jar is built from
`src/jvm/watch/agent` with `javac` against ASM, the `rtswatch/impl` classes and ASM under
`isolated/` and `Premain-Class: rtswatch.Agent`, as the Gradle build of [Watching](#watching)
lays it out. Only the server needs it; any other JVM the variable reaches (Gradle's own) writes
empty windows.

Per request, Tomcat hands the header to the agent as it starts on the request
(`CoyoteAdapter.service`), before any filter. Everything that request's thread then runs, and
the SQL it sends, is the test's, until the thread's next request. What any thread ran before
the first request came, on any thread, is the start (`w start`): the framework coming up, the
ORM's check of the tables, the migration tool's catalog queries, start-up beans. The rest is
`unattributed`: scheduled and background work, work handed to another thread, and requests
without the header. A suite that sends `<spec>::`, with no title, from outside any test (a `beforeAll`
that signs users in) has those requests kept as the spec's own: what they ran selects every test
of that spec.

Every request the suite sends has to carry the header, or what it ran lands in `unattributed`
and a change there selects every test. In a Playwright suite that takes more than the default
context: a spec's own `browser.newContext()`, a page route that answers with `route.continue()`
or `route.fetch()` (which skip the context's routes), and API calls made from a `beforeAll` all
need it stamped. A page's service worker goes through the context's routes (Playwright 1.62 and
later), so a context route that stamps covers it. An app whose own server calls the backend (a
server-rendered admin app) cannot pass the header on, and lands in `unattributed` too.

With every request stamped, what is left in `unattributed` is scheduled jobs, and work
a request hands to another thread (an executor, an `@Async` method): the agent does not carry a
request's test across threads. Scheduled jobs that read a table make a migration of that table
select every test, which is right while nothing says which tests what the job does can reach.

`jobs=<pattern>` in the options declares scheduled jobs: classes whose binary name (`a/b/C`)
matches, such as `jobs=.*Job`. What a thread runs outside any request while a method of one is
on its stack (the outermost, when there are several) is that job's, in a window `w job <class>`;
what sets a job up (its constructor, run at the start) is noted in `unattributed`, and `select`
counts a method of a job's own class (or a class nested in it) with the job wherever it ran. The graph says which specs a job
reaches: a `job:` node owns the job's one class file, and the specs that link the node are those
whose assertions can see what it does.

The windows are written every five seconds, so a server stopped without its shutdown hooks
loses little.

`record` joins the recordings given: a test's methods and SQL are the union over them, since one
run of a suite does not run all of a test's code every time (timing, caches, what the data
holds). It keeps a fingerprint of each method seen (code and declaration), the outline of its
class (fields, declarations seen from outside, constructors), and the migrations as they were.
It prints how big `unattributed` is and the drift: for each recording, the share of the methods
it saw a test run that no other recording saw that test run.

`select` compares that with the classes and migrations as they are now. A test is selected when
a method it ran changed or is gone, when the outline of a class it ran a method of changed, or
when the migrations its SQL reaches changed (as in [Migrations](#migrations); what a library
sent with no code of the project behind it, the ORM's check at the start, counts for no test).
When any of that changed for `unattributed`, `all` is true: every test that drives the server
is selected, until that bucket is told apart. When it changed for a job, every test of the specs
linking the job's `job:` node in `--graph` is selected (as `<spec>::`), and the job is listed
under `jobs`; a job no node names, or any job when no graph is given, counts as `unattributed`.
A method or table a job and `unattributed` both saw still selects every test.

When it changed for the start, `smoke` is true (with the reasons under `start`), not `all`: the
caller adds its smoke tests, as the graph's `@smoke` does. What the start runs is not any test's
behaviour; what can go wrong there is that the server no longer starts (or no longer passes its
start-up checks), and then every test fails, so one test shows it. A catalog query at the start
(`t *`, which any migration reaches) thus selects the smoke tests, and a migration selects those
plus the tests whose own requests or jobs name its tables. A method the start and a request both
ran is still the request's test's, and one the start and `unattributed` both ran still selects
every test. The start ends with the first request, not with the application being ready: work a
start-up listener does after the server took a request (a health probe) lands in
`unattributed`, which is wider, not narrower.

Taken for granted, besides what [Full-context tests](#full-context-tests) takes for granted:

- Each request is served on one thread, start to end (Spring MVC on Tomcat). Coroutines or
  asynchronous handling move work to `unattributed`, which is safe and wide.
- A change outside the compiled main classes and the migrations (settings files, the gateway,
  a new class no test ran) is not seen here; it is left to the graph stack.
- A test that was not observed is not selected: it is the caller's to run it.
