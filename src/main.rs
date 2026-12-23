use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

use clap::Parser;
use dejatest::cache::{CacheError, execute_cached};
use dejatest::cli::{Action, Cli};
use dejatest::git::GitRepo;
use dejatest::stats::{EventLog, StatsSummary};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let action = match cli.into_action() {
        Ok(action) => action,
        Err(err) => {
            eprintln!("dejatest: {err}");
            return ExitCode::from(2);
        }
    };

    let cwd = match env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => {
            eprintln!("dejatest: failed to determine current directory: {err}");
            return ExitCode::from(1);
        }
    };

    match action {
        Action::Run { fresh, command } => match execute_cached(&command, &cwd, fresh, None) {
            Ok(report) => exit_code_from_i32(report.exit_code),
            Err(CacheError::Run(err)) => {
                eprintln!("dejatest: {err}");
                ExitCode::from(err.exit_code())
            }
            Err(err) => {
                eprintln!("dejatest: {err}");
                ExitCode::from(1)
            }
        },
        Action::Stats => run_stats(&cwd),
        Action::Shim(_) => {
            eprintln!("dejatest: not implemented yet");
            ExitCode::from(2)
        }
    }
}

fn run_stats(cwd: &std::path::Path) -> ExitCode {
    let common_dir = match GitRepo::discover_common_dir(cwd) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("dejatest: {err}");
            return ExitCode::from(1);
        }
    };

    let log = EventLog::for_common_dir(&common_dir);
    let events = match log.read_all() {
        Ok(events) => events,
        Err(err) => {
            eprintln!("dejatest: failed to read stats log: {err}");
            return ExitCode::from(1);
        }
    };

    let rendered = StatsSummary::from_events(&events).render();
    let mut stdout = io::stdout();
    if let Err(err) = stdout.write_all(rendered.as_bytes())
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        eprintln!("dejatest: failed to write stats: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

fn exit_code_from_i32(code: i32) -> ExitCode {
    if code == 0 {
        ExitCode::SUCCESS
    } else if let Ok(byte) = u8::try_from(code) {
        ExitCode::from(byte)
    } else {
        ExitCode::from(1)
    }
}
