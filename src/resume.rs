//! Watch-mode OSC 7577 resume command.

use crate::cli::{Cli, View};
use crate::github::Repo;
use clap::CommandFactory;
use std::ffi::OsString;
use std::io::{self, Write};
use uncurses::event::Input;
use uncurses::program::{Program, ProgramResume};

pub(crate) struct Resume {
    argv: Vec<String>,
    cwd: String,
    view_index: usize,
}

impl Resume {
    pub(crate) fn capture(repo: &Repo) -> Result<Self, ()> {
        Self::from_parts(
            std::env::current_exe().map_err(|_| ())?.into_os_string(),
            std::env::current_dir().map_err(|_| ())?.into_os_string(),
            std::env::args_os().skip(1),
            repo,
        )
    }

    pub(crate) fn from_parts(
        exe: OsString,
        cwd: OsString,
        original: impl IntoIterator<Item = OsString>,
        repo: &Repo,
    ) -> Result<Self, ()> {
        let exe = exe.into_string().map_err(|_| ())?;
        let cwd = cwd.into_string().map_err(|_| ())?;
        let input = original
            .into_iter()
            .map(|arg| arg.into_string().map_err(|_| ()))
            .collect::<Result<Vec<_>, _>>()?;
        if input.iter().any(|arg| arg.chars().any(char::is_control)) {
            return Err(());
        }
        let command = Cli::command();
        let mut argv = vec![exe];
        let mut input = input.into_iter();
        let mut end_options = false;
        while let Some(arg) = input.next() {
            if arg == "--" {
                end_options = true;
                break;
            }
            let (name, attached) = arg.strip_prefix("--").map_or(("", false), |long| {
                long.split_once('=')
                    .map_or((long, false), |(n, _)| (n, true))
            });
            let takes_value = command.get_arguments().any(|option| {
                option.get_long() == Some(name) && option.get_action().takes_values()
            });
            let replaced = matches!(name, "repo" | "view");
            if !replaced {
                argv.push(arg);
            }
            if takes_value
                && !attached
                && let Some(value) = input.next()
                && !replaced
            {
                argv.push(value);
            }
        }
        argv.push(format!("--repo={}/{}", repo.owner, repo.name));
        let view_index = argv.len() + 1;
        argv.extend(["--view".into(), String::new()]);
        if end_options {
            argv.push("--".into());
            argv.extend(input);
        }
        Ok(Self {
            argv,
            cwd,
            view_index,
        })
    }

    pub(crate) fn report<I: Input, O: Write>(
        &self,
        program: &mut Program<I, O>,
        view: View,
    ) -> io::Result<()> {
        let mut argv: Vec<&str> = self.argv.iter().map(String::as_str).collect();
        argv[self.view_index] = match view {
            View::Mine => "mine",
            View::Reviews => "reviews",
        };
        let mut report = ProgramResume::new(&argv);
        report.cwd = Some(&self.cwd);
        program.set_program_resume(&report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn normalizes_resume_arguments_and_preserves_other_values() {
        let repo = Repo::parse("owner/project").unwrap();
        for args in [
            vec![
                "--repo",
                "other/repo",
                "--view",
                "mine",
                "--link-format=--view",
                "--no-bell",
            ],
            vec![
                "--repo=other/repo",
                "--view=mine",
                "--link-format",
                "words with spaces",
                "--only=mine,merged",
                "--",
            ],
        ] {
            let resume = Resume::from_parts(
                "/usr/bin/prowl".into(),
                "/work".into(),
                args.iter().map(OsString::from),
                &repo,
            )
            .unwrap();
            let mut argv = resume.argv.clone();
            let view = argv.iter().position(|arg| arg == "--view").unwrap();
            argv[view + 1] = "reviews".into();
            let parsed = Cli::try_parse_from(&argv).unwrap();
            assert_eq!(parsed.repo.as_deref(), Some("owner/project"), "{argv:?}");
            assert_eq!(parsed.view, View::Reviews, "{argv:?}");
            assert_eq!(
                argv.iter().filter(|arg| arg.starts_with("--repo=")).count(),
                1
            );
            assert_eq!(argv.iter().filter(|arg| *arg == "--view").count(), 1);
            if args.contains(&"--no-bell") {
                assert!(parsed.no_bell);
                assert_eq!(parsed.link_format, "--view");
            } else {
                assert_eq!(parsed.link_format, "words with spaces");
                assert_eq!(parsed.only.unwrap().len(), 2);
            }
        }
    }

    #[test]
    fn repo_starting_with_a_hyphen_round_trips() {
        let original = Cli::try_parse_from(["prowl", "--repo=-owner/project"]).unwrap();
        let repo = Repo::parse(original.repo.as_deref().unwrap()).unwrap();
        let resume = Resume::from_parts(
            "/usr/bin/prowl".into(),
            "/work".into(),
            ["--repo=-owner/project".into()],
            &repo,
        )
        .unwrap();
        let mut argv = resume.argv.clone();
        argv[resume.view_index] = "mine".into();
        assert_eq!(Cli::try_parse_from(argv).unwrap().repo, original.repo);
    }

    #[test]
    fn quota_argument_survives_normalization_without_baking_defaults() {
        let repo = Repo::parse("owner/project").unwrap();
        for args in [
            vec!["--max-quota-usage", "50"],
            vec!["--max-quota-usage=50"],
            vec![],
        ] {
            let resume = Resume::from_parts(
                "prowl".into(),
                "/work".into(),
                args.iter().map(OsString::from),
                &repo,
            )
            .unwrap();
            let mut argv = resume.argv.clone();
            argv[resume.view_index] = "mine".into();
            let cli = Cli::try_parse_from(&argv).unwrap();
            assert_eq!(cli.max_quota_usage, if args.is_empty() { 0 } else { 50 });
            assert_eq!(
                argv.iter().any(|arg| arg.starts_with("--max-quota-usage")),
                !args.is_empty()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_utf8_arguments() {
        use std::os::unix::ffi::OsStringExt;
        let repo = Repo::parse("owner/project").unwrap();
        assert!(
            Resume::from_parts(
                "/usr/bin/prowl".into(),
                "/work".into(),
                [OsString::from_vec(vec![0xff])],
                &repo,
            )
            .is_err()
        );
        assert!(
            Resume::from_parts(
                "/usr/bin/prowl".into(),
                OsString::from_vec(vec![0xff]),
                [],
                &repo,
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_controls_in_replaced_arguments() {
        let repo = Repo::parse("owner/project").unwrap();
        assert!(
            Resume::from_parts(
                "/usr/bin/prowl".into(),
                "/work".into(),
                ["--repo".into(), "\nowner/project".into()],
                &repo,
            )
            .is_err()
        );
    }
}
