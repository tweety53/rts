# Concepts

## Keys

Every test unit gets a key: a hash of everything that can change its outcome. The key is made of
named components (a unit's own code, its resources, the build files, and so on). A unit is stale
when its current key has no remembered result, and the components that differ from last time are
the reported reason.

Each language stack decides what a unit is and what it depends on, and knows how to build and run
it. Selection, recording, the state file and the output are shared.

## Commands

The form is always `rts <stack> <command>`. The stack's options say where the project is.

| Command | Does |
|---------|------|
| `run` | builds, selects, runs only the stale units, records the green ones |
| `select [--no-prepare] [--out FILE] [--explain]` | builds like `run` (unless `--no-prepare`), prints the stale units and why (with `--explain`, also `fresh_units`: the units nothing changed under, so the two name every unit the stack keys); `--out` writes them as the stack's own test filter |
| `record --results PATH [--selected FILE] [--complete] [--since SECONDS]` | remembers the results of a run you started yourself |
| `seed` | declares every unit up to date without running it |
| `analyze [--units]` | shows how the units are classified |

Shared options: `--state FILE` (required except for `analyze`) and `--scope TEXT`, which keeps
test tasks apart and defaults to the stack's own.

## Output

One JSON object per step, with the same fields for every stack. `run` prefixes its two lines with
`rts: ` because the build tool's output shares the stream.

```json
{"stack":"jvm","units":800,"stale":200,"expected_to_run":40,"kinds":{"boot":8,"pure":30,"slice":2},"reasons":{"boot:executed":8,"pure:reach":28,"pure:new":2,"slice:reach":2}}
{"stack":"jvm","green":39,"failing":["com.acme.FooTest"],"absent":0,"no_result":160,"seconds":34.5,"exit":1}
```

- `stale`: units with no remembered result for their current key.
- `expected_to_run`: stale units minus those that produced no result last time (helpers, tests
  the task excludes). `kinds` and `reasons` count these.
- `reasons`: `<kind>:<components that changed>`, or `new`.
- `absent`: asked to run in a completed run and produced no result; not asked again until they
  change.
- `no_result`: the same in a run that did not complete; still stale.

## State

One JSON file, the same shape for every stack: scope, then unit, then the keys it is known under
(at most 64, each `green`, `absent` or `seed`) and the component hashes behind the latest key.
Keys are content hashes over paths relative to the repository, so every worktree can share one
file. The stack's name and rules version are part of each key.

Runs in several worktrees can use the file at the same time:

- A result recorded in one worktree counts in another only when every input has the same
  content there, because the key is made of that content.
- Recording is one locked step (the lock is the `<state>.lock` file beside it): the file is read
  again, the run's results are added and it is replaced, so no run drops what another recorded
  while its tests ran.
- A save replaces the file in one step, so a run selecting meanwhile reads either the old file
  or the new one, never half of one.
- Two worktrees can still run the same stale unit at the same time; both results are recorded.

A stack that learns inputs by running (next section) also keeps, per unit, what its last four
differing green runs used. Each stands for itself: the unit is up to date when its own code and
everything one of those runs used are unchanged. So a run in another worktree, or a commit
later, that saw the unit use something else does not undo the earlier one, and going back needs
no run.

Inputs that several units share are kept once, beside the units, with the checks passed under
them. The units of a project use the same inputs by the thousand, so the file holds the text of
each input once (`strings`) and the lists are numbers into that table.

## Derived and observed inputs

A stack can find a unit's inputs in two ways, and may use both:

- **Derived**, without running anything: `Analysis::components`. The jvm stack works this way
  for every test class but those that start the whole application.
- **Observed**, by watching the unit run: the stack returns what each unit used with its result,
  and `Analysis::observed` hashes the current values of those inputs. A unit is then up to date
  when its derived components are unchanged and everything it used last time still has the
  same value. Code that has never been watched always runs. The go and playwright-wasm stacks work
  this way for every unit, the jvm stack for full-context test classes.

`Analysis::observes` says per unit which of the two applies. An observed unit is remembered only
by `run`: `record` cannot know what it used, and `seed` leaves it out.

A unit that produced no result the last time it was asked for (a helper, a test the task
excludes) is asked again without being watched, so it does not make every run a watched one. If
it does produce a result one day, it is watched on the run after.

Observation is sound for the same reason as in any build cache: with the code and every input
read so far unchanged, the unit reads the same next input.

## Shared inputs and their check

Some inputs are set up once and used by many units: a started application that a dozen test
classes share. A stack can report them apart from a unit's own inputs (`UnitResult::shared`,
`Execution::shared`); they are stored once and passed to `Analysis::observed` with the unit's
own.

Part of what is shared matters to every user alike only in one way: whether the set-up still
works. `Analysis::shared_check` names that part and hashes it. When the hash is one no unit has
passed under, a single unit using the shared inputs is selected, with the check's name as its
reason. A passing run records the check, so going back to an earlier state selects nothing. If
the selected unit fails, it is selected again until it passes; the other users are not run in
the meantime.

Two rules keep that to one unit, and keep it honest:

- Shared inputs get a new id when their content changes, and only the units that ran again
  carry the new one. When a unit whose own code (its derived components) is unchanged runs
  again and, of what it shares, one id is gone and one is new, the new id joins the **line** of
  the old one: the same thing, as found at different times. What it shares under the same id as
  before stays apart from that. One unit checks for a whole line, and a passing unit vouches
  for every id on the lines of what it shared.
- A stale unit does the checking for what it shared only when its own code is unchanged. One
  whose own code changed may set up something else than it did, so another user is selected
  beside it.
