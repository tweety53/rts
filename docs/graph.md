# The graph stack

```sh
rts graph run --root . --repo fe=gymie-frontend --repo be=gymie --repo adm=gymie-admin-frontend \
  --pw-arg=--workers=5 --state FILE
```

A Playwright suite that tests code living in other checkouts. What each spec depends on comes
from a hand-written graph in the Playwright checkout (`rts/graph.json`); nothing is learned by
running. A unit is a spec file, or, with `--per-test`, a test (see below).

Options: `--root` (the Playwright checkout), `--graph` (the graph, relative to the root, default
`rts/graph.json`), `--repo PREFIX=NAME|PATH` (a checkout the graph's globs name by prefix;
repeat), `--pw-arg` (an argument for `playwright test`, repeatable; the arguments are also the
default scope). `--suite FILE` keeps only the units of the spec files it lists (one per line,
such as `rts/small-suite.txt`); their keys are those of the whole suite.

A `--repo` NAME is a sibling checkout, found like the suite's own `env.ts` finds the backend:
when the root is a worktree (`<projects>/<x>-worktrees/<name>`), the worktree of the same name
(`<projects>/<repo>-worktrees/<name>`, or `<projects>/<repo>/.worktrees/<name>`) comes first,
then the main checkout `<projects>/<repo>`. A value with a `/` is a path.

## Running

`run` starts `npx playwright test --reporter=list,json <stale specs>` in the root, with the
`--pw-arg`s. The stack under test must already be up; rts neither starts nor rebuilds it, so the
running services have to be built from the checkouts it reads. There is no build step.

A spec passes when every test it ran passed on the first try: a flaky test (green only on a
retry) or a failing one fails it, and only passing specs are recorded. A spec whose tests were
all skipped, or that no project of the config runs, has no result; after a run that exited 0 it
is not asked again until its key changes. `record --results` reads a JSON report the same way.

Keys are content hashes over paths relative to each checkout, so a second worktree whose inputs
have the same content skips the specs another worktree ran green, through the shared state file.

## Per test

With `--per-test` a unit is a test, `<spec>:<line>` (the line of its `test(` call), run as
`playwright test <spec>:<line>` and recorded from the report's per-test line. Its key holds:

- `spec`: the spec outside every test (imports, hooks, local helpers, describe heads) and the
  test's own body; editing one test re-runs that test, editing anything else every test of it.
  The spec's snapshots and mockups count for every test.
- `helpers`: the imported helper files without the helper definitions the test does not reach
  (a definition is reached when the test, a local helper it reaches, or another reached
  definition names it); `plumbing` helpers and code outside any definition always count.
- The graph's components from the spec's hand links and the links of the test's own facts (the
  endpoints and tags in its body, the hooks and the helpers it reaches).

Tests are the lines calling `test(`, `test.only(`, `test.skip(`, `test.fixme(` or `test.fail(`
with a literal title, or the same on a name bound to `test` (`import { test as base }`,
`const test = base.extend(...)`). A spec with a test whose title is not a literal (`test(id,
...)` in a loop) stays one unit. Results are kept apart from spec-file results (`graph-test-1`).

## The UI tests' frontend, observed

With `--observed-frontend <list>`, where `<list>` is the `playwright-wasm` stack's
`--test-list-from` file, the frontend's main Kotlin sources (`fe:` files under
`src/<set>Main/kotlin/`) leave the keys of the units of the specs that file names, except `api/` and
`android/` specs (the wasm stack never runs their frontend): those tests' frontend code is left to the `playwright-wasm` stack ([playwright-wasm.md](playwright-wasm.md)), which keys each test on the
functions it is seen to run. A run selects what either stack finds stale. Everything else stays:
the nodes keep their files for ownership, the lint and the screens' routes (a route still reaches
the specs driving a screen whose API method calls it), and frontend resources, build files and
`api/` and `android/` specs and the specs the list leaves out are keyed as before.

## What the stack reads from the graph

- `nodes`: each with `files` (globs prefixed by checkout, `fe:`, `be:`, `adm:`, `pw:`; a `$VAR`
  prefix comes from `vars`; `glob#Decl` owns one top-level Kotlin declaration of a file),
  `deps`, `deps_rev`, `touches`, `paths` (endpoint routes, `{}` one segment), `tables`
  (migration tables, globs) and the flags `probe`, `all`, `inert`, `named` (a spec list).
  `uses` (this stack only; `rts-select.mjs` ignores it) is a `deps` edge followed one step: a
  node reached over `deps` brings what it `uses`, but not what that uses or depends on in turn.
- `specs`: every spec file and the nodes it links to by hand.
- `plumbing`: helpers every spec runs (sign-in, waits); a spec's facts do not follow them.
- `springKeys`: backend setting keys (regular expressions) and the node they go to;
  `multipart` stands for the controllers taking multipart bodies.
- `headerNodes`: a CORS header and the nodes that send it beyond what the frontend code shows.

A file is owned by the nodes whose matching glob has the most literal characters. The units are
the spec files `specs` lists.

### What a spec reaches

Its hand-written links; the endpoint nodes of the `/api` and `/admin` paths its text and the
feature helpers it calls name (sign-in and admin plumbing paths aside); the owners of the
frontend files declaring the test tags and rooms it names (a room
`expectRoom` waits for, or the one `signInAt` starts a test on through the saved back stack, so
a test starting there does not pass through Home); the theme (`vis:theme`) for a
`fidelity/` spec and the server clock (`be:clock`) for one calling `pinServerDay(`. Those are
followed over `deps`: the result is the spec's closure (`analyze --units` shows it).

## The key

| Component | Hash of |
|-----------|---------|
| `spec` | the spec file, its `-snapshots/` and `.mockups` |
| `helpers` | the Playwright files it imports, followed through their imports |
| `config` | `playwright.config.ts` and what it imports |
| a node id (`scr:cardio-plan`, `ep:cycles`) | everything the node owns, for every node whose change reaches the spec (below) |
| `route:<path>` (`route:/api/week`) | the backend code serving the route, for the specs naming the path (in their text or the helpers they call) and those driving a screen whose API method calls it: a screen they link by hand or through their tags, not one they reach only through another node's `deps` |
| `smoke` | gateway code and settings, Spring's own keys, keys nothing reads: for the smoke specs (those with `@smoke` tests, and the `api/` suite) |
| `migrations` | migrations naming no table, or one no node owns: every spec |
| `unowned` | every file no node owns: every spec |

A node's change reaches a spec when the node, or a node its `deps_rev` or `touches` lists, is in
the spec's closure; when one of those has `named` listing the spec; when it is an `all` node
(every spec); or when it is a `probe` node and the spec is a smoke spec: one with `@smoke` tests,
or one of the `api/` suite, as in the script's smoke tail. `inert` nodes, test
code and Markdown reach nothing.

Some files are split before ownership:

- A migration (`db/migration/V*.sql`) goes to the nodes owning the tables it creates, alters,
  indexes or writes.
- Each line of the backend's `application*.yml` goes to the node `springKeys` names for its key,
  or to the nodes owning the code that reads the key (`${key}`, `@ConfigurationProperties`), or,
  for Spring's own keys and keys nothing reads, to `smoke`.
- The gateway's `application*.yml`: each endpoint node gets which route serves each of its
  paths (route id and target), so a route moved in front of it reaches it; an allowed CORS
  header goes to the nodes sending it; the rest (filters, the sign-in routes, other settings)
  to `smoke`. Gateway code goes to `smoke`.
- Backend main Kotlin owned by feature nodes is split into pieces: each member function, and,
  outside any, the top-level declaration around it. A piece goes to the routes it serves, found
  as `rts-select.mjs` finds them: its own mapping, else the handlers naming it, else the
  handlers naming a function that names it (at most 30 such); `smoke` too when security or web
  filter code names it. A piece above every declaration (imports), or whose routes do not
  resolve or number more than 15, goes to the file's owners.
  Unlike the script, a name counts only from a file that can call into the piece's file: its
  own package, a package it imports, a file declaring a type it names, or an implementation of
  such a type. A private function is called from its own file only: it serves the routes of the
  handlers there naming it, when only handlers do, and otherwise goes to the file's owners. So a
  handler starting to call a library function (`.trim()`) does not move an unrelated project
  function of the same name onto its route.
- A Kotlin file with declarations owned apart: each such declaration to its own node, the rest
  of the file to the file's owners.

Gateway and settings edits therefore never select every spec by themselves.

Comments and layout are not part of any hash: Kotlin, Java and TypeScript are hashed as a token
stream (a comment that starts a line dropped, a line break kept only where a statement could end
on it), SQL and YAML without comment and blank lines.
A private or internal constant with a plain value that nothing in the frontend's or backend's
main sources reads (`private val GAP = 24.dp` whose name occurs nowhere else) is left out too,
as the script drops an added one; once something reads it, it counts again.

## The lint

`analyze`, `select` and `run` run the graph's lint first and stop with its failures listed:

- every source file has an owner (frontend `shared/src`, `webApp/src` and build files, backend
  main sources and build files, every admin TypeScript, JSON and CSS file, every Playwright
  file but the specs, their assets and the helpers; migrations are owned through their tables);
- every route a backend controller maps, outside the sign-in plumbing, has an endpoint node;
- every spec file has a `specs` entry, every entry names an existing spec and existing nodes,
  and every `named` list names existing specs;
- every spec reaches a feature node (`harness`, or a node that is not a probe);
- every endpoint a spec names lands on an endpoint node.

## How it differs from `scripts/rts-select.mjs`

The script reads the same graph but selects from a diff: it diffs each checkout against a base,
classifies each change and selects the tests it reaches, then appends a smoke tail every time.
The stack keeps a remembered green result per spec under a key made of content, so:

- Nothing is diffed and no base is needed: a spec runs when its key has no green result, in any
  worktree. Going back to an earlier state selects nothing.
- The unit is a spec file, or with `--per-test` a test; the script lists tests the same way but
  misses tests declared through a renamed `test` (`base(...)`) or with a computed title.
- The smoke tail is not appended to every run: a shell or gateway change re-runs the smoke specs
  (`@smoke` tests and the `api/` suite, without the script's first test per screen); a change to
  nothing selects nothing.
- A file no node owns re-runs every spec (the script selects its `named:unowned` list). A
  `playwright.config.ts`, package or migration-with-unknown-table change re-runs every spec, as
  in the script.
- Backend Kotlin is narrowed to routes as in the script, but by piece: a piece's routes are found
  from the current code, not from a diff.
- A helper change re-runs every spec importing the helper file; the script narrows it to the
  tests calling the changed function.

## The gymie graph with every file owned

`fixtures/gymie/graph.json` is the suite's `rts/graph.json` (at 4a20f19) with the 53 files no
node owned given an owner; `graph.json.diff` beside it shows the lines. Tooling, editor, hook,
Docker, agent, script and test-fixture files become `inert`; the Gradle wrapper and properties,
the wasm lock files and the Compose stability config, which change what is built, join the
build nodes (`all:be-runtime`, `probe:fe-shell`). It also links `tests/cardio.spec.ts` and
`fidelity/cardio.spec.ts`, which drive the cardio log sheet (`cardio_log_*` tags), to
`scr:cardio-log`, which no spec reached: its tags are built at run time, so the derived tag
links miss it. Its endpoint nodes reach `ep:access`, `ep:friends` and `ep:week-owners` over
`uses` instead of `deps`, so a Home spec (`scr:home` -> `ep:week`) still reaches
`ep:week-owners` but no longer the access and friends code behind it.
Use it with `--graph` until the suite's graph carries the same lines.

## Limits

- The answer is only as good as the graph: a dependency it does not record is not seen. The lint
  catches unowned files and unmapped routes, not a wrong edge.
- Route matching for backend pieces is by name, not type, at most two hops, with caps. Names
  only count between files that can see each other, which keeps an unrelated function of the
  same name off a route, but a common method name inside one package can still pick a wrong
  route. A deeper name-matched call graph was tried and dropped: it picked more specs on most
  backend changes, because hub names such as `toResponse` resolve to dozens of functions.
- Frontend Kotlin counts per file. Keying it by the top-level declarations the driven screens
  can run, found by name from source, was tried and dropped: by name, the code a spec drives
  reaches about 92% of the frontend's declarations even within Kotlin's import rules, so it
  selected the same specs as file keys and made `analyze` slower.
- Resolving a backend call by its receiver's declared type was tried and dropped: on the
  measured faults it changed no selection (the remaining width comes from node-level fallbacks
  and from which specs reach a route, not from name collisions), and following a private
  function through its file's callers picked one more spec for the week fault.
- Keying a frontend API client method by the routes it calls was tried and dropped: the cardio
  start method is called from the Home row state, which most specs drive, so the cardio client
  fault picked 41 specs instead of the 26 that reach `ep:cardio`.
- The running stack is not checked: results describe the checkouts, and are only true when the
  services under test were built from them.
- Per test, a helper reached only by being passed as a value without its name appearing in the
  test's reach is not seen; a hand link of a spec counts for each of its tests.
- Data the tests share in the database is not an input.
