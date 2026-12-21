# The playwright-wasm stack

Playwright end-to-end tests of a Kotlin/Wasm web app, run against the app a development server
is already serving.

```sh
rts playwright-wasm run --root ../gymie-playwright --test-list-from specs.txt --state FILE
```

Options:

- `--root`: the Playwright checkout (where `playwright.config.ts` is).
- `--test-list-from`: a file naming the spec files to keep, one per line relative to the root
  (`#` starts a comment). Only their tests are units. Required.
- `--frontend-root`: the checkout the served app is built from. Default: like the Playwright
  checkout's `env.ts` finds the backend. From a worktree `<x>-worktrees/<name>`, the worktree
  `<frontend-repo>-worktrees/<name>` beside it when there is one, else the main checkout
  `<frontend-repo>` beside it. From a main checkout, `<frontend-repo>` beside it.
- `--frontend-repo`: that repository's directory name (default `gymie-frontend`).
- `--wasm`: the app's development wasm, relative to the frontend root, with its `.wasm.map`
  beside it. Default: the one Kotlin builds under
  `<module>/build/compileSync/wasmJs/main/developmentExecutable/kotlin/`.
- `--project`: a Playwright project to run, repeatable. The projects are also the default scope.

Only `run` records: a result is worth remembering only together with what the test ran of the
app. `select` and `analyze` work as everywhere; `record` and `seed` refuse.

`run --units-from FILE` runs exactly the units the file names (one per line, as `select --out`
writes them; `#` comments and blank lines skipped), stale or not, instead of the stale ones, and
watches and records them the same way. A selection made outside rts (a graph over the backend and
other repositories) goes through it, so its green tests are still remembered with their hits. A
line naming no unit of the run is an error, before anything runs; an empty list runs nothing.

The state file can be shared by every worktree: keys hold no paths or commits, each save replaces
the file in one step (written beside it, then renamed), and a run loads, records and saves under
a lock on a file next to it, so runs finishing together do not drop each other's results. The
limit: the lock is advisory and local (`flock`), so a state file on a network file system, or a
writer that does not go through rts, is not covered.

## Units

A unit is one test in one project, named as Playwright's `--test-list` file names it:
`[project] › file › describe › title`. They come from `playwright test --list --reporter=json`
over the listed specs. A unit tagged `@smoke` has the kind `smoke`; the others are `test`.

## Keys

Paths in a key are relative to their repository's root and named per repository (`pw:` for the
Playwright checkout, `fe:` for the frontend), so worktrees share results when the contents match.
Functions are named by their names in the build (`fn:`), never by their place in it. No commit
ever enters a key. A repository without a worktree is read from its main checkout's
working tree, uncommitted changes included.

1. **Derived components**:
   - `spec`: the spec file, the files of the Playwright checkout it imports directly or not
     (fixtures, helpers), `playwright.config.ts` and what it imports, `package.json` and
     `package-lock.json`.
   - `baselines`: everything under the spec's `<spec>-snapshots/` and `<spec>.mockups/`.
   - `frontend-unwatched`: the frontend files no instrumented function comes from, and the app's
     build files (see below). Any change to them runs every test.
2. **Watching the run** (`src/playwright/wasm.rs`). Before the tests start, rts instruments a copy
   of the app's wasm: every function the source map traces to a file of the frontend gets a
   slot (a source path is read from the map's directory, else the frontend root, else the
   module directory above the map's `build/`, as Kotlin 2.5 writes it in a single-module
   project, so `--frontend-root` can be the Gradle root in every layout), a byte of a memory the module gains and exports as `rts_hits`, which the function sets
   on entry. The bytes are added in front of each body without re-encoding anything, so Wasm GC,
   exceptions and string builtins pass through; the extra memory needs multi-memory when the
   module has a memory of its own (Kotlin/Wasm imports one), which current browsers have.
   Functions the compiler generates have no place in the source map (data class members,
   serializers, constructors); one gets a slot too when its name names a class declared at the
   top level of a frontend file, a lambda of a function declared there (`<function>$lambda…`, `$slambda…`: an incremental build can leave it out of the source map), or a file's property initialiser.
3. **The fixture** of the Playwright checkout does the rest, and only when `RTS_HITS_DIR` is set.
   rts puts the served build (`original.wasm`) and the instrumented copy (`app.wasm`) there; the
   fixture serves the copy in place of a byte-identical original, reads the set bytes back from
   every page (on `pagehide` too, so reloads lose nothing) and writes
   `hits/<project>-<retry>-<test id>.json` per test (the test id is `<spec>::<title path>`), in two windows: `startup`, what a page ran until the
   app landed, and `body`, what it ran after. The app has landed once a `screen_*` tag is live in
   `window.gymieTagBounds()`, checked every frame from the page's load: the first screen the app
   draws, on every load and reload (it is the tag `signIn`'s `expectRoom('home')` waits for). A
   page may name the screen it lands on (`window.__rtsLandOn`, set by the fixture's `signInAt`,
   which opens a spec straight on its screen by seeding the app's saved back stack): then only that
   screen's tag ends the window, since the app draws Home for a frame before it restores the
   stack. At that moment the set bytes are taken as the start-up and cleared. A page that never lands (no
   screen drawn, frames stopped by a paused `page.clock`) reports all it ran as `body`. A test
   whose pages never got the instrumented build (the served app is another build, or an
   API-only test) has no hits.
4. **Observed components** `fn <name>`, one per function of the app the test ran after landing,
   each the function's key in the current build (`src/playwright/functions.rs`, below), or
   `missing` when the build has no function by that name. A stale test's reasons name the
   functions that changed, so `select --explain` shows them.
5. **The start-up check.** A function a test ran before landing and never after is not part of
   its key. The run puts all such functions of all its tests in one shared input
   (`start-up <hash>`), and `start-up` is its check (`docs/concepts.md`, shared inputs): when one
   of them changed or is gone, one test that shares it runs, not all of them, and its pass
   records the check. The rule, per test:

   | Ran before landing | Ran after landing | Keyed |
   |---|---|---|
   | yes | yes | to the test (a state holder built at start-up and used later is the test's) |
   | yes | no | to the start-up check |
   | no | yes | to the test |
   | nothing ran after landing (never landed) | | everything to the test |

   A function with no stable name in either window leaves the test unremembered. The trade: a
   function that only ran at start-up but whose effect a test sees later (an initial value set in
   a constructor and never set again) is checked by one test, not by the test that sees it.

A green test is remembered only with hits. One that ran nothing of the app (an API-only test)
runs every time, as does one that never ran.

## Function keys

A test's observed inputs are the names of the functions it ran (`fn:<name>`). A function is
found again in another build by its name in the name section; when several functions share a
name (lambdas, overloads), by the name and the first 12 characters of its key
(`Foo$lambda.invoke ~1a2b3c4d5e6f`). Such a function whose code changes is `missing` in the new
build, which counts as changed, as does any function whose name is gone. The key is a hash of
the function's own type and its body read operator by operator, with every reference by index
replaced by what it stands for:

| Reference | Replaced by |
|-----------|-------------|
| function (`call`, `return_call`, `ref.func`) | its name, or an import's `module.field` |
| global (`global.get`, `global.set`) | its name, or an import's `module.field` |
| type (struct, array, function, block, reference types) | its name in the name section when no other type has it or every type of that name has the same structure (an incremental build can emit copies), else a hash of its structure with the types it refers to replaced the same way, three levels deep |
| package of a function-reference adapter class (`Function0_bound1_A`, `SuspendFunction1_bound3_AAA`, `KSuspendFunction0R_bound1_A`) in a function, type or global name | dropped: the compiler puts one such class per shape in the package of whichever file it compiles first, so the package moves with the build order |
| data segment (`array.new_data`, `memory.init`, …) | a hash of the segment's bytes |
| tag (`throw`, `catch`) | its name, or an import's `module.field` |
| string literal id (the `i32.const` before `global.get <literal>; call _stringLiteral…`) | dropped: the id is the literal's place in the module's pool, the global names the literal |
| class id (the `i64.const` of the id a class's `<class>_rtti` global carries, read after its `global.get; i32.const; i32.const`) | the class's name |
| interface id (the `i64.const` of an id that a `_rtti` global lists as implemented) | `interface`: no global names an interface |
| absolute source path inside a global's name (the compiler writes the source file's path into the signature literals of function references) | cut to the module directory (`shared/src/…`): a build cache hands one checkout's output to another, so the path says nothing about the code |
| string literal passed straight to Compose's `sourceInformation`, `sourceInformationMarkerStart` or `traceEventStart` | `source information`: it holds source lines and offsets for tooling and tracing, so an edit above a composable shifts it without changing what the composable does |
| `global.set` of a constant (or a string literal) into a global nothing reads | dropped with its constant: the global is not imported or exported, and no initializer, element segment or function that can run (one something calls, refers to, exports or starts with) reads it, so the store has no effect, as for an unused private property whose getter nothing calls. A store of a computed value stays |

**Class and interface ids.** The Kotlin compiler numbers classes and interfaces with 64-bit ids
that change for many of them when any class is added or renamed: renaming one property of an
enum in `BodyCalculatorModels.kt` renumbered 1,270 of 11,760 classes, and every `is` check
against a renumbered interface then read as changed code. The ids are read from the `_rtti`
globals, so a body names the class instead; an interface has no global of its own, so its id reads `interface`, and a change from
one interface to another in an `is` check goes unseen unless something else in the body changes
with it.

Not normalized: locals, labels, struct field numbers, alignments, offsets, tables, element
segments and other constants. They say what the code does, not where something else landed. A
reference with nothing stable to name it (an unnamed function or global, an element segment)
keeps its index, so a shift makes the function count as changed. A body the reader cannot decode
is keyed by its bytes. Unknown counts as changed, never as the same.

**Callees.** The key takes in the keys of the functions the body calls that have no slot but
belong to a package of the frontend (the compiler's code, `$lambda`, coroutine state machines
it did not place): their change shows in their callers. Callees with a slot are left out (if one
ran it is a hit of its own; if not, it does not matter), and so is library code: the build files
that pin libraries are watched as files. A cycle names the function it comes back to instead of
following it. The callees' keys are taken in sorted, not in the order of their indices, which move
between builds.

What stays file-level: `spec`, `baselines` and `frontend-unwatched` (resources, constants and
declarations without code, build files).

Two builds of the same commit from separate `git archive` exports gave byte-identical wasm, so
every function keeps its key; the second build most likely took the first one's output from the
Gradle build cache, which is also why checkout paths have to be cut from names.

## Starting on the screen under test

Every test that starts at Home runs Home's code after landing, so a change to Home selects it. A
spec about one screen can start there instead: the fixture's `signInAt(page, user, routes,
screen)` seeds the back stack the app restores on load (`gymie.routeStack`, `RouteStackStore.kt`)
and lands on `screen_<screen>`. Home then runs only for the frame before the restore, which is
start-up. Specs about navigation or Home itself keep `signIn`, so Home stays covered by them.

## Checks before a run

`run` and `select` (without `--no-prepare`) refuse when a listed spec is missing, when a spec
imports no fixture that reads `RTS_HITS_DIR`, or when a file of the app's source sets is newer
than the wasm build: the dev server would serve code the observation does not describe. They
also refuse a build whose source map names no file of a module that builds for wasm (its
`build.gradle.kts` mentions `wasmJs`): Kotlin maps only what it compiled, so a module taken
from the build cache would have none of its functions watched.

## Unwatched frontend files

`frontend-unwatched` is made of:

- the files of the source sets the source map names (`shared/src/commonMain/` and so on) that no
  slot stands for: declarations without code of their own (interfaces, `expect` declarations,
  constants), resources (`composeResources`, `index.html`, icons);
- the root's `*.gradle.kts`, `gradle/libs.versions.toml`, `gradle.properties`, and the
  `build.gradle.kts` and `webpack.config.d/` of the modules the source sets are in.

## Limits

- Granularity is the function, but every test runs the app's start-up and shell (entry point,
  navigation, theme), so a change to a function there runs every test.
- Results recorded at one build carry to another only through the functions they share by name:
  a library upgrade or a rename makes the functions it touches `missing`, and the tests that ran
  them stale.
- Code the Kotlin compiler inlines (`inline fun`, `const val`) is part of its callers' bodies; a
  change to it shows only in the functions it was inlined into, which is right for what ran but
  says nothing of code the test did not reach.
- Functions present only in the new build were never watched; a test reaches them only through a
  caller that changed (the call is part of the caller's body).
- A `const val` is inlined where it is used, so a change to one in a file that also has code is
  seen only through the tests that ran that code.
- A generated function whose name says no more than its package (a companion's serializer) has
  no slot.
- The backend, the database and migrations are not inputs. Neither are the libraries of the app
  beyond the build files that pin them.
- Contexts a test opens itself (`browser.newContext()`) are not watched; their pages' functions
  are not counted.
- What a test runs is not fixed: background work (prefetch, sync, profile reads) lands before
  or after the test ends, or before or after the app lands, at random. Two recordings of the
  same 67 tests at the same build differed in 2.4% of each test's own functions (29 of about
  1,220 on average); a function a test ran only in the recording that was not kept is not part
  of its key.
- The start-up window ends when the app lands, not when its own reads (prefetch, sync) are done.
  Ending it at network quiet moved the prefetch out of every key, but also the drawing the
  landing screen does once its data arrives: a test that lands and takes a screenshot then keeps
  almost nothing of its own. Measured on 20 specs: a session row's name drawn in upper case
  failed four tests and two of them were not selected; a crash in the prefetch failed 65 and 57
  were not selected. So the prefetch, the read cache and the sync stay in most tests' keys, and
  a change to them runs most tests.
- What only the harness makes the app run (`window.gymieTagBounds()`, `TagBounds.kt`) stays in
  every test's key, so a change to it runs every test. Leaving it to the start-up check instead
  took 16 functions out of every key and changed no commit's selection, while an inverted
  `covered` flag in it failed 66 tests of which the check ran one.
- A retried test's attempts count together: their hits are joined, and a test that passed only
  on a retry (`flaky`) counts as failing.
