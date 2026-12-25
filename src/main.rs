use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

use clap::Parser;
use dejatest::cache::{RunOptions, execute_cached_to_exit_code};
use dejatest::cli::{Action, Cli};
use dejatest::explain::explain_command_to_exit_code;
use dejatest::git::GitRepo;
use dejatest::stats::{EventLog, StatsSummary};

const SETUP_INSTRUCTIONS: &str = include_str!("../SETUP.md");

fn main() -> ExitCode {
    let cli = Cli::parse();
    let action = match cli.into_action() {
        Ok(action) => action,
        Err(err) => {
            let _ = writeln!(io::stderr(), "dejatest: {err}");
            return ExitCode::from(2);
        }
    };

    match action {
        Action::Setup => run_setup(),
        Action::Run {
            fresh,
            verbose,
            scopes,
            command,
        } => {
            let Some(cwd) = current_dir_or_report() else {
                return ExitCode::from(1);
            };
            let options = RunOptions {
                fresh,
                verbose,
                scopes,
            };
            execute_cached_to_exit_code(&command, &cwd, &options)
        }
        Action::Stats { reset } => {
            let Some(cwd) = current_dir_or_report() else {
                return ExitCode::from(1);
            };
            run_stats(&cwd, reset)
        }
        Action::Explain { scopes, command } => {
            let Some(cwd) = current_dir_or_report() else {
                return ExitCode::from(1);
            };
            explain_command_to_exit_code(&command, &cwd, &scopes)
        }
    }
}

fn current_dir_or_report() -> Option<std::path::PathBuf> {
    match env::current_dir() {
        Ok(cwd) => Some(cwd),
        Err(err) => {
            let _ = writeln!(
                io::stderr(),
                "dejatest: failed to determine current directory: {err}"
            );
            None
        }
    }
}

fn run_setup() -> ExitCode {
    let mut stdout = io::stdout();
    if let Err(err) = stdout.write_all(SETUP_INSTRUCTIONS.as_bytes())
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        let _ = writeln!(
            io::stderr(),
            "dejatest: failed to write setup instructions: {err}"
        );
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn run_stats(cwd: &std::path::Path, reset: bool) -> ExitCode {
    let common_dir = match GitRepo::discover_common_dir(cwd) {
        Ok(dir) => dir,
        Err(err) => {
            let _ = writeln!(io::stderr(), "dejatest: {err}");
            return ExitCode::from(1);
        }
    };

    let log = EventLog::for_common_dir(&common_dir);
    if reset {
        if let Err(err) = log.reset() {
            let _ = writeln!(io::stderr(), "dejatest: failed to reset stats log: {err}");
            return ExitCode::from(1);
        }
        let mut stdout = io::stdout();
        if let Err(err) = stdout.write_all(b"Cleared dejatest stats for this repository.\n")
            && err.kind() != io::ErrorKind::BrokenPipe
        {
            let _ = writeln!(io::stderr(), "dejatest: failed to write stats: {err}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }

    let events = match log.read_all() {
        Ok(events) => events,
        Err(err) => {
            let _ = writeln!(io::stderr(), "dejatest: failed to read stats log: {err}");
            return ExitCode::from(1);
        }
    };

    let rendered = StatsSummary::from_events(&events).render();
    let mut stdout = io::stdout();
    if let Err(err) = stdout.write_all(rendered.as_bytes())
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        let _ = writeln!(io::stderr(), "dejatest: failed to write stats: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}
