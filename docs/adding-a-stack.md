# Adding a stack

A stack is one module under `src/` plus one variant of `StackCommand` in `src/main.rs`. It
implements the two traits in `src/stack.rs`:

- `Analysis`: the units, a kind label for each, and its components (named hashes). The names
  become the reasons in the output, so they should say what changed. A stack that observes also
  implements `observes` and `observed`, and `shared_check` when units share inputs whose set-up
  one of them can check for all.
- `Stack`: `prepare` (build), `analyze`, `execute` (run exactly these units and return their
  results, with what the observed ones used), `read_results`, and `filter_lines`.

Selection, recording, the loop and the output need no change; `src/engine.rs` tests them against
an in-memory stack.
