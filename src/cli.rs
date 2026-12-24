use std::ffi::OsString;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "dejatest",
    version,
    about = "Skip test runs that already happened on identical code.",
    after_help = "Environment:\n  DEJATEST_FRESH=1    Force a real run and replace any stored result\n  DEJATEST_DISABLE=1  Bypass caching completely (takes precedence over --fresh)",
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true
)]
pub struct Cli {
    /// Force a real run and replace any stored result
    #[arg(long)]
    pub fresh: bool,

    /// Limit the working-tree hash to specific path(s) (repeatable)
    #[arg(long = "scope", value_name = "PATH")]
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
    Stats,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Run {
        fresh: bool,
        scopes: Vec<OsString>,
        command: Vec<OsString>,
    },
    Stats,
}

impl Cli {
    pub fn into_action(self) -> Result<Action, String> {
        if let Some(subcommand) = self.subcommand {
            return Ok(match subcommand {
                Command::Stats => Action::Stats,
            });
        }

        if self.scopes.iter().any(|s| s.is_empty()) {
            return Err("empty --scope path; pass a non-empty file or directory path".into());
        }

        if self.command.first().is_none_or(|arg| arg.is_empty()) {
            return Err(
                "missing or empty command; usage: dejatest [--fresh] [--scope <path>]... -- <cmd> [args...]"
                    .into(),
            );
        }

        Ok(Action::Run {
            fresh: self.fresh,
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

    #[test]
    fn cli_parsing_cases() {
        let cases: &[(&str, &[&str], Result<Action, ()>)] = &[
            (
                "basic command",
                &["dejatest", "--", "mix", "test"],
                Ok(Action::Run {
                    fresh: false,
                    scopes: vec![],
                    command: os_vec(&["mix", "test"]),
                }),
            ),
            (
                "fresh and repeatable scopes before separator",
                &[
                    "dejatest", "--fresh", "--scope", "backend", "--scope", "shared", "--", "mix",
                    "test", "--trace", "--fresh",
                ],
                Ok(Action::Run {
                    fresh: true,
                    scopes: os_vec(&["backend", "shared"]),
                    command: os_vec(&["mix", "test", "--trace", "--fresh"]),
                }),
            ),
            (
                "command named stats after separator",
                &["dejatest", "--", "stats", "--verbose"],
                Ok(Action::Run {
                    fresh: false,
                    scopes: vec![],
                    command: os_vec(&["stats", "--verbose"]),
                }),
            ),
            (
                "empty argument after executable preserved",
                &["dejatest", "--", "echo", ""],
                Ok(Action::Run {
                    fresh: false,
                    scopes: vec![],
                    command: os_vec(&["echo", ""]),
                }),
            ),
            (
                "stats subcommand",
                &["dejatest", "stats"],
                Ok(Action::Stats),
            ),
            ("missing command fails", &["dejatest"], Err(())),
            ("empty separator fails", &["dejatest", "--"], Err(())),
            ("empty executable fails", &["dejatest", "--", ""], Err(())),
            (
                "empty scope fails",
                &["dejatest", "--scope", "", "--", "pytest"],
                Err(()),
            ),
            (
                "fresh with subcommand fails",
                &["dejatest", "--fresh", "stats"],
                Err(()),
            ),
            (
                "scope with subcommand fails",
                &["dejatest", "--scope", "backend", "stats"],
                Err(()),
            ),
            (
                "bare command without separator fails",
                &["dejatest", "mix", "test"],
                Err(()),
            ),
        ];

        for (name, argv, expected) in cases {
            let parsed = Cli::try_parse_from(*argv)
                .map_err(|_| ())
                .and_then(|cli| cli.into_action().map_err(|_| ()));
            assert_eq!(parsed, *expected, "case: {name}");
        }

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
                    scopes: vec![non_utf8.clone()],
                    command: vec![OsString::from("pytest"), non_utf8],
                },
                "case: unix non-UTF-8 argument is preserved"
            );
        }
    }
}
