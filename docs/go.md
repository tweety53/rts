# The go stack

```sh
rts go run --root . --module . --go-arg=-short --prepare "make generate" --state FILE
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
