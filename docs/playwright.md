# The playwright stack

Playwright end-to-end tests of a Kotlin/Wasm web app, run against the app a development server
is already serving.

```sh
rts playwright run --root ../gymie-playwright --test-list-from specs.txt --state FILE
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

## Units

A unit is one test in one project, named as Playwright's `--test-list` file names it:
`[project] › file › describe › title`. They come from `playwright test --list --reporter=json`
over the listed specs. A unit tagged `@smoke` has the kind `smoke`; the others are `test`.

## Keys

Paths in a key are relative to their repository's root and named per repository (`pw:` for the
Playwright checkout, `fe:` for the frontend), so worktrees share results when the contents match.
No commit ever enters a key. A repository without a worktree is read from its main checkout's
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
   slot, a byte of a memory the module gains and exports as `rts_hits`, which the function sets
   on entry. The bytes are added in front of each body without re-encoding anything, so Wasm GC,
   exceptions and string builtins pass through; the extra memory needs multi-memory when the
   module has a memory of its own (Kotlin/Wasm imports one), which current browsers have.
   Functions the compiler generates have no place in the source map (data class members,
   serializers, constructors); one gets a slot too when its name names a class declared at the
   top level of a frontend file, or a file's property initialiser.
3. **The fixture** of the Playwright checkout does the rest, and only when `RTS_HITS_DIR` is set.
   rts puts the served build (`original.wasm`) and the instrumented copy (`app.wasm`) there; the
   fixture serves the copy in place of a byte-identical original, reads the set bytes back from
   every page (on `pagehide` too, so reloads lose nothing) and writes
   `hits/<testId>-<retry>.json` per test. A test whose pages never got the instrumented build
   (the served app is another build, or an API-only test) has no hits.
4. **Observed component** `frontend`: the files of the slots the test ran, by content.

A green test is remembered only with hits. One that ran nothing of the app (an API-only test)
runs every time, as does one that never ran.

## Checks before a run

`run` and `select` (without `--no-prepare`) refuse when a listed spec is missing, when a spec
imports no fixture that reads `RTS_HITS_DIR`, or when a file of the app's source sets is newer
than the wasm build: the dev server would serve code the observation does not describe.

## Unwatched frontend files

`frontend-unwatched` is made of:

- the files of the source sets the source map names (`shared/src/commonMain/` and so on) that no
  slot stands for: declarations without code of their own (interfaces, `expect` declarations,
  constants), resources (`composeResources`, `index.html`, icons);
- the root's `*.gradle.kts`, `gradle/libs.versions.toml`, `gradle.properties`, and the
  `build.gradle.kts` and `webpack.config.d/` of the modules the source sets are in.

## Limits

- Granularity is the file: a test depends on every file one of whose functions it ran. Every
  test runs the app's start-up and shell (entry point, navigation, theme), so a change there
  runs every test.
- A `const val` is inlined where it is used, so a change to one in a file that also has code is
  seen only through the tests that ran that code.
- A generated function whose name says no more than its package (a companion's serializer) has
  no slot.
- The backend, the database and migrations are not inputs. Neither are the libraries of the app
  beyond the build files that pin them.
- Contexts a test opens itself (`browser.newContext()`) are not watched; their pages' functions
  are not counted.
- A retried test's attempts count together: their hits are joined, and a test that passed only
  on a retry (`flaky`) counts as failing.
