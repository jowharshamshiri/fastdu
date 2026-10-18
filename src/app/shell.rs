//! Running a shell in the directory being browsed.

use std::ffi::OsStr;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use crate::errors::strerror;

/// Shell used to run the configured shell command.
pub(super) const SYSTEM_SHELL: &str = "/bin/sh";

/// The command to run: `FASTDU_SHELL`, else `SHELL`, else the system shell.
pub(super) fn shell_command() -> std::ffi::OsString {
    std::env::var_os("FASTDU_SHELL")
        .or_else(|| std::env::var_os("SHELL"))
        .unwrap_or_else(|| SYSTEM_SHELL.into())
}

/// Runs `shell` through the system shell in `dir`, the way system(3) does:
/// interrupt and quit signals are ignored while waiting. Returns the error
/// message to show, if any.
pub(super) fn run_shell(dir: &Path, shell: &OsStr) -> Option<String> {
    match std::fs::metadata(dir) {
        Err(e) => {
            return Some(format!(
                "ERROR: Can't change directory: {} ({})",
                dir.to_string_lossy(),
                strerror(&e)
            ));
        }
        Ok(m) if !m.is_dir() => {
            return Some(format!(
                "ERROR: Can't change directory: {} (Not a directory)",
                dir.to_string_lossy()
            ));
        }
        Ok(_) => {}
    }
    let mut cmd = Command::new(SYSTEM_SHELL);
    cmd.arg("-c").arg(shell).current_dir(dir);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            Ok(())
        });
    }
    // SAFETY: changing dispositions of signals; restored right after.
    let (old_int, old_quit) = unsafe {
        (
            libc::signal(libc::SIGINT, libc::SIG_IGN),
            libc::signal(libc::SIGQUIT, libc::SIG_IGN),
        )
    };
    let status = cmd.status();
    // SAFETY: restoring the previous dispositions.
    unsafe {
        libc::signal(libc::SIGINT, old_int);
        libc::signal(libc::SIGQUIT, old_quit);
    }
    match status {
        Ok(st) if st.code().is_some_and(|c| c != 127) => None,
        _ => Some(format!(
            "ERROR: Can't execute shell interpreter: {}",
            shell.to_string_lossy()
        )),
    }
}
