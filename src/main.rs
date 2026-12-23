use std::env;
use std::process::ExitCode;

use clap::Parser;
use dejatest::cache::{CacheError, execute_cached};
use dejatest::cli::{Action, Cli};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let action = match cli.into_action() {
        Ok(action) => action,
        Err(err) => {
            eprintln!("dejatest: {err}");
            return ExitCode::from(2);
        }
    };

    match action {
        Action::Run { fresh, command } => {
            let cwd = match env::current_dir() {
                Ok(cwd) => cwd,
                Err(err) => {
                    eprintln!("dejatest: failed to determine current directory: {err}");
                    return ExitCode::from(1);
                }
            };
            match execute_cached(&command, &cwd, fresh, None) {
                Ok(report) => exit_code_from_i32(report.exit_code),
                Err(CacheError::Run(err)) => {
                    eprintln!("dejatest: {err}");
                    ExitCode::from(err.exit_code())
                }
                Err(err) => {
                    eprintln!("dejatest: {err}");
                    ExitCode::from(1)
                }
            }
        }
        Action::Stats | Action::Shim(_) => {
            eprintln!("dejatest: not implemented yet");
            ExitCode::from(2)
        }
    }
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
