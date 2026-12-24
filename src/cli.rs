use std::ffi::OsString;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "dejatest",
    version,
    about = "Skip test runs that already happened on identical code.",
    after_help = "Environment:\n  DEJATEST_FRESH=1    Force a real run and replace any stored result\n  DEJATEST_DISABLE=1  Bypass caching completely (takes precedence over --fresh)\n  DEJATEST_VERBOSE=1  Print why runs were stored or skipped to stderr",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
pub struct Cli {
    /// Force a real run and replace any stored result
    #[arg(long)]
    pub fresh: bool,

    /// Print cache decisions (stored, dirty paths, skipped reasons) to stderr
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Limit the working-tree hash to specific path(s) or `@name` from `[scopes]` (repeatable)
    #[arg(long = "scope", value_name = "PATH|@NAME")]
    pub scopes: Vec<OsString>,

    /// Test command and arguments to execute (after `--`)
    #[arg(last = true, required = true, value_name = "CMD")]
    pub command: Vec<OsString>,

    #[command(subcommand)]
    pub subcommand: Option<Command>,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// Show cache hit rate and time saved for this repository
    Stats {
        /// Clear recorded statistics for this repository
        #[arg(long)]
        reset: bool,
    },
    /// Explain whether a command would hit or miss the cache without running it
    Explain {
        /// Limit the working-tree hash to specific path(s) or `@name` from `[scopes]` (repeatable)
        #[arg(long = "scope", value_name = "PATH|@NAME")]
        scopes: Vec<OsString>,

        /// Test command and arguments to inspect (after `--`)
        #[arg(last = true, required = true, value_name = "CMD")]
        command: Vec<OsString>,
    },
    /// Print setup instructions for a coding agent
    Setup,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Run {
        fresh: bool,
        verbose: bool,
        scopes: Vec<OsString>,
        command: Vec<OsString>,
    },
    Stats {
        reset: bool,
    },
    Explain {
        scopes: Vec<OsString>,
        command: Vec<OsString>,
    },
    Setup,
}

impl Cli {
    pub fn into_action(self) -> Result<Action, String> {
        if let Some(subcommand) = self.subcommand {
            return match subcommand {
                Command::Stats { reset } => Ok(Action::Stats { reset }),
                Command::Explain { scopes, command } => {
                    if scopes.iter().any(|s| s.is_empty()) {
                        return Err(
                            "empty --scope path; pass a non-empty file or directory path".into(),
                        );
                    }
                    if command.first().is_none_or(|arg| arg.is_empty()) {
                        return Err(
                            "missing or empty command; usage: dejatest explain [--scope <path>]... -- <cmd> [args...]"
                                .into(),
                        );
                    }
                    Ok(Action::Explain { scopes, command })
                }
                Command::Setup => Ok(Action::Setup),
            };
        }

        if self.scopes.iter().any(|s| s.is_empty()) {
            return Err("empty --scope path; pass a non-empty file or directory path".into());
        }

        if self.command.first().is_none_or(|arg| arg.is_empty()) {
            return Err(
                "missing or empty command; usage: dejatest [--fresh] [--verbose] [--scope <path>]... -- <cmd> [args...]"
                    .into(),
            );
        }

        Ok(Action::Run {
            fresh: self.fresh,
            verbose: self.verbose,
            scopes: self.scopes,
            command: self.command,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_vec(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn run_action(fresh: bool, verbose: bool, scopes: &[&str], cmd: &[&str]) -> Action {
        Action::Run {
            fresh,
            verbose,
            scopes: os_vec(scopes),
            command: os_vec(cmd),
        }
    }

    #[test]
    fn cli_parsing_cases() {
        let cases: &[(&str, &[&str], Action)] = &[
            (
                "basic command",
                &["dejatest", "--", "mix", "test"],
                run_action(false, false, &[], &["mix", "test"]),
            ),
            (
                "fresh, verbose, and repeatable scopes before separator",
                &[
                    "dejatest",
                    "--fresh",
                    "--verbose",
                    "--scope",
                    "backend",
                    "--scope",
                    "shared",
                    "--",
                    "mix",
                    "test",
                    "--trace",
                    "--fresh",
                ],
                run_action(
                    true,
                    true,
                    &["backend", "shared"],
                    &["mix", "test", "--trace", "--fresh"],
                ),
            ),
            (
                "short verbose flag before separator",
                &["dejatest", "-v", "--", "pytest"],
                run_action(false, true, &[], &["pytest"]),
            ),
            (
                "command named stats after separator",
                &["dejatest", "--", "stats", "--verbose"],
                run_action(false, false, &[], &["stats", "--verbose"]),
            ),
            (
                "empty argument after executable preserved",
                &["dejatest", "--", "echo", ""],
                run_action(false, false, &[], &["echo", ""]),
            ),
            (
                "stats subcommand",
                &["dejatest", "stats"],
                Action::Stats { reset: false },
            ),
            (
                "stats reset subcommand",
                &["dejatest", "stats", "--reset"],
                Action::Stats { reset: true },
            ),
            (
                "explain subcommand with scope",
                &["dejatest", "explain", "--scope", "@backend", "--", "pytest"],
                Action::Explain {
                    scopes: os_vec(&["@backend"]),
                    command: os_vec(&["pytest"]),
                },
            ),
            ("setup subcommand", &["dejatest", "setup"], Action::Setup),
        ];

        for (name, argv, expected) in cases {
            let parsed = Cli::try_parse_from(*argv).unwrap().into_action().unwrap();
            assert_eq!(parsed, *expected, "case: {name}");
        }

        assert_invalid_cli_cases();

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;

            let non_utf8 = OsString::from_vec(vec![0xff, 0xfe]);
            let argv = vec![
                OsString::from("dejatest"),
                OsString::from("--scope"),
                non_utf8.clone(),
                OsString::from("--"),
                OsString::from("pytest"),
                non_utf8.clone(),
            ];
            let parsed = Cli::try_parse_from(argv).unwrap().into_action().unwrap();
            assert_eq!(
                parsed,
                Action::Run {
                    fresh: false,
                    verbose: false,
                    scopes: vec![non_utf8.clone()],
                    command: vec![OsString::from("pytest"), non_utf8],
                },
                "case: unix non-UTF-8 argument is preserved"
            );
        }
    }

    fn assert_invalid_cli_cases() {
        let error_cases: &[(&str, &[&str])] = &[
            ("missing command fails", &["dejatest"]),
            ("empty separator fails", &["dejatest", "--"]),
            ("empty executable fails", &["dejatest", "--", ""]),
            (
                "empty scope fails",
                &["dejatest", "--scope", "", "--", "pytest"],
            ),
            (
                "fresh with subcommand fails",
                &["dejatest", "--fresh", "stats"],
            ),
            ("fresh with setup fails", &["dejatest", "--fresh", "setup"]),
            (
                "verbose with subcommand fails",
                &["dejatest", "--verbose", "stats"],
            ),
            (
                "scope with subcommand fails",
                &["dejatest", "--scope", "backend", "stats"],
            ),
            (
                "bare command without separator fails",
                &["dejatest", "mix", "test"],
            ),
        ];
        for (name, argv) in error_cases {
            let parsed = Cli::try_parse_from(*argv)
                .map_err(|_| ())
                .and_then(|cli| cli.into_action().map_err(|_| ()));
            assert!(parsed.is_err(), "case: {name}");
        }
    }
}
