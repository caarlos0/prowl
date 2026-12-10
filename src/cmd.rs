//! Subprocess creation with the OSC 7577 resume token stripped.

use std::ffi::OsStr;
use std::process::Command;

#[allow(clippy::disallowed_methods)]
pub(crate) fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.env_remove(uncurses::ansi::program_resume::TOKEN_ENV);
    command
}
