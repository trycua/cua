// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clean exit when a finite CLI command's reader closes its output early.
//!
//! The CLI prints through `println!`/`eprintln!`, which panic with
//! `failed printing to stdout: <io error>` when the reader of a pipe has gone
//! away (for example `cua-driver status | head -3`). Rust ignores `SIGPIPE`, so
//! the write returns `EPIPE` on Unix, and Windows reports `ERROR_NO_DATA` /
//! `ERROR_BROKEN_PIPE`; both map to [`std::io::ErrorKind::BrokenPipe`].
//!
//! Restoring the default `SIGPIPE` disposition process-wide would also kill
//! the CLI silently when an internal socket or worker pipe closes, hiding the
//! diagnostics those paths already report. Instead, finite commands install a
//! panic hook that recognises only a broken pipe on the process's own stdout or
//! stderr and reports shell status 141 (SIGPIPE on Unix for commands without
//! a completion event). Every other panic keeps the previous
//! hook's behavior.
//!
//! Long-lived transports (`mcp`, `serve`, and bare invocation, which runs MCP)
//! do not install the hook, so their existing per-task panic handling is
//! unchanged.

use std::io::ErrorKind;

/// Exit status a shell reports for a process terminated by `SIGPIPE`.
pub const BROKEN_PIPE_EXIT_CODE: i32 = 128 + 13;

/// Install the broken-pipe hook when argv names a finite command.
pub fn install_for_finite_command(args: &[String]) {
    if crate::cli::is_long_lived_transport_command(args) {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied());
        if message.is_some_and(is_broken_pipe_print_panic) {
            terminate_for_broken_pipe();
        }
        previous(info);
    }));
}

/// True only for the standard library's stdout/stderr print panic whose
/// underlying OS error is a broken pipe on the current platform.
pub fn is_broken_pipe_print_panic(message: &str) -> bool {
    let Some(error) = message
        .strip_prefix("failed printing to stdout: ")
        .or_else(|| message.strip_prefix("failed printing to stderr: "))
    else {
        return false;
    };
    let Some(code) = error
        .trim_end()
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once("(os error "))
        .and_then(|(_, code)| code.parse::<i32>().ok())
    else {
        return false;
    };
    std::io::Error::from_raw_os_error(code).kind() == ErrorKind::BrokenPipe
}

fn terminate_for_broken_pipe() -> ! {
    // Keep the shell-visible exit code of an observed command. Unobserved
    // commands (including children of older launchers) retain SIGPIPE.
    if crate::cli::complete(BROKEN_PIPE_EXIT_CODE) {
        std::process::exit(BROKEN_PIPE_EXIT_CODE);
    }
    #[cfg(unix)]
    // SAFETY: restoring the default disposition and raising a signal on the
    // current process are async-signal-safe libc calls with no Rust invariants.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::raise(libc::SIGPIPE);
    }
    std::process::exit(BROKEN_PIPE_EXIT_CODE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print_panic(stream: &str, error: std::io::Error) -> String {
        format!("failed printing to {stream}: {error}")
    }

    #[test]
    fn recognises_the_platform_broken_pipe_print_panic() {
        #[cfg(unix)]
        let codes = [libc::EPIPE];
        // ERROR_BROKEN_PIPE and ERROR_NO_DATA ("The pipe is being closed.").
        #[cfg(windows)]
        let codes = [109, 232];
        for code in codes {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(is_broken_pipe_print_panic(&print_panic("stdout", error)));
            let error = std::io::Error::from_raw_os_error(code);
            assert!(is_broken_pipe_print_panic(&print_panic("stderr", error)));
        }
    }

    #[test]
    fn keeps_other_print_failures_and_panics_visible() {
        #[cfg(unix)]
        let other = libc::ENOSPC;
        #[cfg(windows)]
        let other = 112; // ERROR_DISK_FULL
        let error = std::io::Error::from_raw_os_error(other);
        assert!(!is_broken_pipe_print_panic(&print_panic("stdout", error)));
        let custom = std::io::Error::new(ErrorKind::BrokenPipe, "synthetic");
        assert!(!is_broken_pipe_print_panic(&print_panic("stdout", custom)));
        assert!(!is_broken_pipe_print_panic(
            "called `Result::unwrap()` on an `Err` value: Broken pipe (os error 32)"
        ));
        assert!(!is_broken_pipe_print_panic("failed printing to stdout"));
    }
}
