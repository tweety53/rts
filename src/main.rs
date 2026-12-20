//! rts, regression test selection: run only the tests whose inputs changed.
//!
//! Every test unit gets a key: a hash of everything that can change its outcome. A unit runs
//! again only when its current key has no remembered green result.
//!
//! Each language stack lives in its own module and answers two questions: what are the units
//! and what does each depend on (`stack::Analysis`), and how are they built, run and read
//! (`stack::Stack`). Everything else is shared: the commands, the state file and the output.

mod engine;
mod golang;
mod graph;
mod hash;
mod jvm;
mod playwright;
mod report;
mod scratch;
mod stack;
mod state;
mod watch;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Display;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::json;

use stack::Stack;
use state::State;

#[derive(Parser)]
#[command(
    version,
    about = "Regression test selection: run only the tests whose inputs changed."
)]
struct Cli {
    #[command(subcommand)]
    stack: StackCommand,
}

/// One variant per language stack. Its options say where the project is; the commands under it
/// are the same for every stack.
#[derive(Subcommand)]
enum StackCommand {
    /// Gradle modules in Kotlin or Java; a unit is a top-level test class.
    Jvm {
        #[command(flatten)]
        target: jvm::Target,
        #[command(subcommand)]
        command: Command,
    },
    /// One Go module; a unit is a package with tests.
    Go {
        #[command(flatten)]
        target: golang::Target,
        #[command(subcommand)]
        command: Command,
    },
    /// A Playwright suite with a hand-written dependency graph; a unit is a spec file.
    Graph {
        #[command(flatten)]
        target: graph::Target,
        #[command(subcommand)]
        command: Command,
    },
    /// Playwright tests of a Kotlin/Wasm app; a unit is one test in one project.
    #[command(name = "playwright-wasm")]
    Playwright {
        #[command(flatten)]
        target: playwright::Target,
        #[command(subcommand)]
        command: Command,
    },
    /// Internal, used as `go test -exec`: starts one test binary with its access log on.
    #[command(hide = true)]
    GoTestExec {
        /// Where the log goes.
        logs: PathBuf,
        /// The test binary and its arguments.
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
}

#[derive(Args)]
struct Store {
    /// File remembering green results. Keys are content hashes, so worktrees can share it.
    #[arg(long)]
    state: PathBuf,
    /// Keeps results of different test tasks apart. Default: the stack's own (its test task).
    #[arg(long)]
    scope: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Build, select, run only the stale units, and record the green ones.
    Run {
        #[command(flatten)]
        store: Store,
        /// Skip the build step; the build outputs on disk must already be current.
        #[arg(long)]
        no_prepare: bool,
        /// Run exactly the units this file names (one per line, as `select --out` writes them),
        /// stale or not, instead of the stale ones; record them the same way.
        #[arg(long)]
        units_from: Option<PathBuf>,
    },
    /// Build, then print which units are stale and why.
    Select {
        #[command(flatten)]
        store: Store,
        /// Skip the build step; the build outputs on disk must already be current.
        #[arg(long)]
        no_prepare: bool,
        /// Write the stale units here, as lines of the stack's own test filter.
        #[arg(long)]
        out: Option<PathBuf>,
        /// List every stale unit with its reasons.
        #[arg(long)]
        explain: bool,
    },
    /// Remember the results of a test run under the current keys.
    Record {
        #[command(flatten)]
        store: Store,
        /// Where the test run left its results, in the stack's format.
        #[arg(long)]
        results: PathBuf,
        /// File from `select --out`: the units the run was asked to run. Default: all.
        #[arg(long)]
        selected: Option<PathBuf>,
        /// The test run finished normally, so asked units without a result are not tests.
        #[arg(long)]
        complete: bool,
        /// Ignore results written before this time (seconds since the epoch).
        #[arg(long)]
        since: Option<u64>,
    },
    /// Declare every unit up to date without running it (after a known green run).
    Seed {
        #[command(flatten)]
        store: Store,
    },
    /// Show how the units are classified.
    Analyze {
        /// One line per unit, with the stack's details about it.
        #[arg(long)]
        units: bool,
    },
}

fn main() -> ExitCode {
    let outcome = match Cli::parse().stack {
        StackCommand::Jvm { target, command } => {
            jvm::Jvm::new(target).and_then(|stack| execute(&stack, command))
        }
        StackCommand::Go { target, command } => {
            golang::Go::new(target).and_then(|stack| execute(&stack, command))
        }
        StackCommand::Graph { target, command } => {
            graph::GraphStack::new(target).and_then(|stack| execute(&stack, command))
        }
        StackCommand::Playwright { target, command } => {
            playwright::Playwright::new(target).and_then(|stack| execute(&stack, command))
        }
        StackCommand::GoTestExec { logs, command } => golang::watch(&logs, &command),
    };
    match outcome {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        // The reader of our output went away (`| head`): nothing left to say.
        Err(error) if closed_pipe(&error) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rts: {error:#}");
            ExitCode::from(2)
        }
    }
}

/// Writes one line of output.
fn print(line: impl Display) -> Result<()> {
    Ok(writeln!(io::stdout(), "{line}")?)
}

fn closed_pipe(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == ErrorKind::BrokenPipe)
}

fn execute(stack: &dyn Stack, command: Command) -> Result<i32> {
    let scope = |store: &Store| store.scope.clone().unwrap_or_else(|| stack.default_scope());
    match command {
        Command::Run {
            store,
            no_prepare,
            units_from,
        } => {
            let only = match &units_from {
                Some(file) => Some(
                    fs::read_to_string(file)
                        .with_context(|| format!("reading {}", file.display()))?,
                ),
                None => None,
            };
            // Prefixed, because the build tool's own output shares the stream.
            return engine::run(
                stack,
                &store.state,
                &scope(&store),
                !no_prepare,
                only.as_deref(),
                &mut |step| {
                    let _ = print(format_args!("rts: {step}"));
                },
            );
        }
        Command::Select {
            store,
            no_prepare,
            out,
            explain,
        } => {
            let (analysis, stale) =
                match engine::prepare_and_select(stack, &store.state, &scope(&store), !no_prepare)?
                {
                    engine::Selected::Failed(code) => return Ok(code),
                    engine::Selected::Ready(analysis, stale) => (analysis, stale),
                };
            if let Some(out) = out {
                fs::write(&out, engine::filter(stack, &stale))
                    .with_context(|| format!("writing {}", out.display()))?;
            }
            print(report::selection(stack.name(), &*analysis, &stale, explain))?;
        }
        Command::Record {
            store,
            results,
            selected,
            complete,
            since,
        } => {
            let analysis = stack.analyze()?;
            let asked = match selected {
                Some(path) => {
                    let text = fs::read_to_string(&path)
                        .with_context(|| format!("reading {}", path.display()))?;
                    Some(engine::filter_units(&*analysis, &text))
                }
                None => None,
            };
            let since = since.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s));
            let results = stack.read_results(&results, since)?;
            let recorded = State::update(&store.state, |state| {
                engine::record(
                    &*analysis,
                    state,
                    &scope(&store),
                    &results,
                    &HashMap::new(),
                    asked.as_ref(),
                    complete,
                )
            })?;
            print(report::recorded(stack.name(), &recorded, None))?;
        }
        Command::Seed { store } => {
            let analysis = stack.analyze()?;
            let seeded = State::update(&store.state, |state| {
                engine::seed(&*analysis, state, &scope(&store))
            })?;
            print(json!({ "stack": stack.name(), "seeded": seeded }))?;
        }
        Command::Analyze { units } => {
            let analysis = stack.analyze()?;
            if units {
                for unit in analysis.units() {
                    print(report::unit(&*analysis, unit))?;
                }
            } else {
                print(report::overview(stack.name(), &*analysis))?;
            }
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use stack::testkit::FakeStack;

    /// The commands alone, without a stack's project options.
    #[derive(Parser)]
    struct Commands {
        #[command(subcommand)]
        command: Command,
    }

    fn prepares(args: &[&str]) -> u32 {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state.json");
        let mut argv = vec!["rts"];
        argv.extend(args);
        argv.extend(["--state", state.to_str().unwrap()]);
        let command = Commands::try_parse_from(argv).unwrap().command;
        let stack = FakeStack::default();
        assert_eq!(execute(&stack, command).unwrap(), 0);
        stack.prepared.get()
    }

    #[test]
    fn select_and_run_build_first_unless_told_not_to() {
        assert_eq!(prepares(&["select"]), 1);
        assert_eq!(prepares(&["select", "--no-prepare"]), 0);
        assert_eq!(prepares(&["run"]), 1);
        assert_eq!(prepares(&["run", "--no-prepare"]), 0);
    }
}
