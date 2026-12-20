# rts

Regression test selection: run only the tests whose inputs changed.

Every test unit gets a key, a hash of everything that can change its outcome. A unit runs again
only when its current key has no remembered green result. The commands, the state file and the
output are the same for every language stack.

| Stack | Unit | Inputs come from | Runs with | Details |
|-------|------|------------------|-----------|---------|
| `jvm` | top-level test class | compiled bytecode, plus the methods a full-application test is seen to run | a Gradle test task | [docs/jvm.md](docs/jvm.md) |
| `go` | package with tests | `go list`, plus what each run is seen to touch | `go test` | [docs/go.md](docs/go.md) |
| `graph` | Playwright spec file | a hand-written dependency graph across checkouts (`rts/graph.json`) | `npx playwright test` against a stack already up | [docs/graph.md](docs/graph.md) |
| `playwright-wasm` | one test in one project | the spec's imports and baselines, plus the code of each app function the test is seen to run (instrumented wasm) | `playwright test --test-list` against a running dev server | [docs/playwright-wasm.md](docs/playwright-wasm.md) |

## Install

```sh
cargo install --path .
```

## Use

```sh
# build, select, run only the stale units, remember the green ones
rts jvm run --root . --module app --task :app:test --state ~/.cache/rts/myrepo.json
rts go run --root . --go-arg=-short --state ~/.cache/rts/myrepo.json
rts graph run --root . --repo fe=gymie-frontend --repo be=gymie --state ~/.cache/rts/suite.json
rts playwright-wasm run --root . --test-list-from specs.txt --state ~/.cache/rts/e2e.json
```

`run` exits with the build or test tool's exit code, or 0 without starting any test when nothing
is stale. The first run has no state, so it runs everything.

| Command | Does |
|---------|------|
| `run` | the whole loop |
| `select [--no-prepare] [--out FILE] [--explain]` | builds like `run` (unless `--no-prepare`), then prints the stale units and why (`--explain` adds `fresh_units`, the units nothing changed under) |
| `record --results PATH` | remembers the results of a run you started yourself |
| `seed` | declares every unit up to date without running it |
| `analyze [--units]` | shows how the units are classified |

Shared options: `--state FILE` (one JSON file; the worktrees of a repository can share it)
and `--scope TEXT` (keeps test tasks apart; each stack has a default).

## More

- [docs/concepts.md](docs/concepts.md): keys, the state file, the output format, derived, observed and shared inputs.
- [docs/jvm.md](docs/jvm.md), [docs/go.md](docs/go.md), [docs/graph.md](docs/graph.md) and
  [docs/playwright-wasm.md](docs/playwright-wasm.md): each stack's options, rules and limits.
- [docs/adding-a-stack.md](docs/adding-a-stack.md): what a new stack implements.
