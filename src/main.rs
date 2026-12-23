use std::process::ExitCode;

use clap::Parser;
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
        Action::Run { .. } | Action::Stats | Action::Shim(_) => {
            eprintln!("dejatest: not implemented yet");
            ExitCode::from(2)
        }
    }
}
