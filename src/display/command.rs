// Copyright 2018-2021 System76 <info@system76.com>
//
// SPDX-License-Identifier: GPL-3.0-only

//! Running display tools (`gnome-randr`, `xrandr`, `hyprctl`, `wlr-randr`, …) as
//! the session user from the privileged daemon.

use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use super::SessionContext;
use crate::errors::DisplayError;

/// `PATH` for the child when the daemon itself has none.
const FALLBACK_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// How long a display tool may run. They normally answer in milliseconds.
const HELPER_TIMEOUT: Duration = Duration::from_secs(10);
/// How much a display tool may print per stream; real output is a few KiB.
const MAX_OUTPUT: usize = 1 << 20;
/// How often a running tool is checked for completion.
const WAIT_POLL: Duration = Duration::from_millis(10);
/// How long to wait for the output of a tool that has already exited.
const OUTPUT_GRACE: Duration = Duration::from_secs(1);

/// Build a command that runs as the session user with the session environment.
///
/// The child starts from a clean environment: only `PATH`, the account's
/// `HOME`/`USER`/`LOGNAME` and the session variables (`WAYLAND_DISPLAY`,
/// `DBUS_SESSION_BUS_ADDRESS`, …) are set, so nothing of the daemon's own
/// (root) environment leaks into a user process.
fn user_command(ctx: &SessionContext, program: &str, args: &[&str]) -> Command {
    let account = &ctx.account;

    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_else(|| FALLBACK_PATH.into()))
        .env("HOME", &account.home)
        .env("USER", &account.name)
        .env("LOGNAME", &account.name)
        .envs(ctx.env.iter());

    // Only switch identity when running as a different user (the daemon is
    // root). `std` also drops the daemon's supplementary groups when it does.
    if unsafe { libc::geteuid() } != account.uid {
        cmd.uid(account.uid).gid(account.gid);
    }

    cmd
}

/// Run an external program as the session user and return its output, whatever
/// its exit status.
///
/// The tool talks to a compositor the session user controls, so the daemon
/// never trusts it to finish or to be brief: it is killed after
/// [`HELPER_TIMEOUT`] and may print at most [`MAX_OUTPUT`] bytes per stream.
pub(super) fn run_as_user(
    ctx: &SessionContext,
    program: &str,
    args: &[&str],
) -> Result<Output, io::Error> {
    log::debug!("Running as {}: {}", ctx.account.name, command_line(program, args));

    let output = run_bounded(user_command(ctx, program, args), HELPER_TIMEOUT, MAX_OUTPUT)
        .map_err(|why| io::Error::new(why.kind(), format!("{}: {}", program, why)))?;
    log::trace!("{} stdout:\n{}", program, String::from_utf8_lossy(&output.stdout));

    Ok(output)
}

/// Read `stream` to its end on a thread, keeping at most `limit` bytes.
///
/// Reading stops (and the pipe closes) past the limit, which is reported as
/// an error. The result arrives on the returned channel.
fn capture<R: Read + Send + 'static>(stream: R, limit: usize) -> Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let mut buffer = Vec::new();
        let result = stream.take(limit as u64 + 1).read_to_end(&mut buffer).and_then(|_| {
            if buffer.len() > limit {
                Err(io::Error::new(io::ErrorKind::InvalidData, "too much output"))
            } else {
                Ok(buffer)
            }
        });
        let _ = tx.send(result);
    });

    rx
}

/// Run `cmd` to completion, killing it (and its process group) when it runs
/// longer than `timeout`, and failing when a stream exceeds `max_output`.
fn run_bounded(mut cmd: Command, timeout: Duration, max_output: usize) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so helpers it starts are killed with it.
        .process_group(0)
        .spawn()?;

    let stdout = capture(child.stdout.take().expect("stdout is piped"), max_output);
    let stderr = capture(child.stderr.take().expect("stderr is piped"), max_output);

    let deadline = Instant::now() + timeout;
    let kill = |child: &mut Child| {
        // SAFETY: plain syscall; the child is its own process group leader
        // and has not been reaped yet, so the id cannot have been reused.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
    };

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(WAIT_POLL),
            Ok(None) => {
                kill(&mut child);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no result after {:?}", timeout),
                ));
            }
            Err(why) => {
                kill(&mut child);
                return Err(why);
            }
        }
    };

    // The child has exited, so its pipes are closed unless a process it left
    // behind still holds them; do not wait on that one for long either.
    let collect = |rx: &Receiver<io::Result<Vec<u8>>>| {
        rx.recv_timeout(OUTPUT_GRACE)
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "output never ended"))?
    };

    let (stdout, stderr) = match (collect(&stdout), collect(&stderr)) {
        (Ok(stdout), Ok(stderr)) => (stdout, stderr),
        (stdout_result, stderr_result) => {
            // Something the tool started still holds a pipe. It is in the
            // tool's process group unless it deliberately left it, and a group
            // that still has members cannot have had its id reused.
            // SAFETY: plain syscall.
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            // Give the reader threads the chance to see the pipes close.
            let _ = (collect(&stdout), collect(&stderr));
            return Err(stdout_result.and(stderr_result).err().unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "output never ended")
            }));
        }
    };

    Ok(Output { status, stdout, stderr })
}

fn command_line(program: &str, args: &[&str]) -> String {
    std::iter::once(program).chain(args.iter().copied()).collect::<Vec<_>>().join(" ")
}

/// Run an external program as the session user, failing unless it exits with
/// status 0.
///
/// This is the single way the backends invoke display tools.
pub(super) fn run_checked(
    ctx: &SessionContext,
    program: &str,
    args: &[&str],
) -> Result<Output, DisplayError> {
    let output = run_as_user(ctx, program, args)?;

    if output.status.success() {
        return Ok(output);
    }

    Err(DisplayError::CommandFailed {
        command: command_line(program, args),
        stderr: failure_text(&output),
    })
}

/// Run an external program as the session user and deserialize the JSON it
/// prints, so malformed or incomplete output names the offending field.
pub(super) fn run_json<T: DeserializeOwned>(
    ctx: &SessionContext,
    program: &str,
    args: &[&str],
) -> Result<T, DisplayError> {
    let output = run_checked(ctx, program, args)?;

    serde_json::from_slice(&output.stdout).map_err(|e| DisplayError::ParseError {
        command: command_line(program, args),
        reason: e.to_string(),
    })
}

/// Extract the diagnostic text from a failed command.
///
/// Some tools (`hyprctl`: `HYPRLAND_INSTANCE_SIGNATURE not set!`, Lua errors, …)
/// print errors to **stdout** and leave stderr empty, so stderr alone would lose
/// the message.
pub(super) fn failure_text(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.trim().is_empty() {
        return stderr.trim().to_string();
    }

    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    use super::*;
    use crate::display::session::{SessionEnv, UserAccount};

    /// A context for the current user, so no privileges are needed to run it.
    fn current_user_context(env: &[(&str, &str)]) -> SessionContext {
        let account = UserAccount {
            name: "tester".to_string(),
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
            home: "/tmp".into(),
        };
        let env = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<SessionEnv>();

        SessionContext { account, env }
    }

    fn failed(stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(1 << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn test_failure_text_falls_back_to_stdout() {
        assert_eq!(
            failure_text(&failed("HYPRLAND_INSTANCE_SIGNATURE not set!", "")),
            "HYPRLAND_INSTANCE_SIGNATURE not set!"
        );
        assert_eq!(failure_text(&failed("ignored", "real error")), "real error");
    }

    /// The child sees the session variables and account, and nothing else of the
    /// daemon's own environment.
    #[test]
    fn test_run_checked_uses_clean_session_environment() {
        let ctx = current_user_context(&[("WAYLAND_DISPLAY", "wayland-7")]);

        let output = run_checked(&ctx, "env", &[]).expect("env runs");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let vars: Vec<&str> = stdout.lines().collect();

        assert!(vars.contains(&"WAYLAND_DISPLAY=wayland-7"));
        assert!(vars.contains(&"HOME=/tmp"));
        assert!(vars.contains(&"USER=tester"));
        assert!(!vars.iter().any(|v| v.starts_with("CARGO_")), "daemon env leaked: {:?}", vars);
    }

    #[test]
    fn test_run_checked_reports_failure() {
        let ctx = current_user_context(&[]);

        match run_checked(&ctx, "sh", &["-c", "echo boom >&2; exit 3"]) {
            Err(DisplayError::CommandFailed { command, stderr }) => {
                assert_eq!(command, "sh -c echo boom >&2; exit 3");
                assert_eq!(stderr, "boom");
            }
            other => panic!("expected CommandFailed, got {:?}", other),
        }
    }

    #[test]
    fn test_run_bounded_kills_a_tool_that_never_finishes() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");

        let started = Instant::now();
        let error = run_bounded(cmd, Duration::from_millis(200), 1024).expect_err("times out");

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A helper that exits but leaves a process holding its output pipes must
    /// not tie up the caller, and that process must not be left running.
    #[test]
    fn test_run_bounded_cleans_up_processes_left_holding_the_pipes() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & exit 0"]);

        let started = Instant::now();
        let error = run_bounded(cmd, Duration::from_secs(10), 1024).expect_err("pipes stay open");

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    }

    #[test]
    fn test_run_bounded_rejects_too_much_output() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "head -c 100000 /dev/zero"]);

        let error = run_bounded(cmd, Duration::from_secs(10), 1024).expect_err("too much");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_run_bounded_returns_output_and_status() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 3"]);

        let output = run_bounded(cmd, Duration::from_secs(10), 1024).expect("runs");

        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
    }
}
