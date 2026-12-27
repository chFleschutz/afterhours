//! Child processes that never open a console window. The app has no console of its own, so on
//! Windows every `git`, `gh` or `claude` it starts would flash one. Start them all through
//! [`command`]; clippy refuses a bare `Command::new` (see `clippy.toml`).

use std::ffi::OsStr;

use tokio::process::Command;

/// A command whose process gets no window.
#[allow(clippy::disallowed_methods)]
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    command
}
