//! Starting, reaping and streaming commands the way PID 1 does. A test binary
//! of its own: the reaper takes every child of the process it runs in, so
//! nothing else here may wait for one.
#![cfg(unix)]

use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use cua_microvm_init::children::{Children, deadline, exit_code};
use cua_microvm_init::{ExecFrame, exec};

/// The children of this process, reaped by one thread for every test.
/// `EXITED` gets every reaped pid with what `WORKLOAD` was at that moment.
static WORKLOAD: AtomicI32 = AtomicI32::new(0);
static EXITED: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());

fn children() -> &'static Children {
    static CHILDREN: OnceLock<&'static Children> = OnceLock::new();
    CHILDREN.get_or_init(|| {
        let children: &'static Children = Box::leak(Box::default());
        std::thread::spawn(move || {
            loop {
                match children.reap() {
                    Ok((pid, _)) => EXITED
                        .lock()
                        .unwrap()
                        .push((pid, WORKLOAD.load(Ordering::SeqCst))),
                    Err(_) => std::thread::sleep(Duration::from_millis(1)),
                }
            }
        });
        children
    })
}

fn sh(script: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(script).stdin(Stdio::null());
    cmd
}

struct Lines(Sender<Vec<u8>>);

impl Write for Lines {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.send(b.to_vec()).map_err(std::io::Error::other)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs `cmd` as an exec request; the frames, until the stream closes.
fn stream(mut cmd: Command, stdin: Option<&[u8]>, timeout: Option<Duration>) -> Vec<ExecFrame> {
    let (to, from): (_, Receiver<Vec<u8>>) = channel();
    exec::run(
        children(),
        &mut cmd,
        stdin.map(<[u8]>::to_vec),
        timeout,
        Lines(to),
    );
    from.iter()
        .map(|line| serde_json::from_slice(&line).unwrap())
        .collect()
}

#[test]
fn a_command_that_exits_at_once_is_always_noticed() {
    // As the workload: the reaper must know its pid when it reaps it.
    for round in 0..50 {
        let child = children()
            .spawn(&mut sh("exit 7"), |pid| {
                // A starter that is slow to say so must not lose the race.
                if round == 0 {
                    std::thread::sleep(Duration::from_millis(200));
                }
                WORKLOAD.store(pid, Ordering::SeqCst);
            })
            .unwrap();
        let pid = child.pid;
        let status = children().wait(pid, deadline(Duration::from_secs(10)));
        assert_eq!(status.map(exit_code), Some(7));
        let mut known = None;
        let until = Instant::now() + Duration::from_secs(10);
        while known.is_none() && Instant::now() < until {
            let exited = EXITED.lock().unwrap();
            known = exited.iter().rev().find(|e| e.0 == pid).map(|e| e.1);
        }
        assert_eq!(known, Some(pid), "the reaper did not know the workload");
    }
}

#[test]
fn a_program_that_cannot_start_is_an_error_every_time() {
    // std waits for such a child itself: the reaper must not take it first.
    for _ in 0..200 {
        let error = children()
            .spawn(&mut Command::new("/nonexistent/program"), |_| {})
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
    let frames = stream(Command::new("/nonexistent/program"), None, None);
    assert!(matches!(&frames[..], [ExecFrame::Error(_)]), "{frames:?}");
}

#[test]
fn only_awaited_statuses_are_kept() {
    // An orphan's status is not the next process's with its pid.
    #[allow(clippy::zombie_processes)] // the reaper takes it
    let orphan = sh("exit 3").spawn().unwrap().id() as i32;
    let until = Instant::now() + Duration::from_secs(10);
    while !EXITED.lock().unwrap().iter().any(|e| e.0 == orphan) {
        children();
        assert!(Instant::now() < until, "the orphan was not reaped");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(children().wait(orphan, deadline(Duration::ZERO)), None);
}

#[test]
fn output_input_and_exit_codes_are_streamed() {
    let frames = stream(sh("cat; echo err >&2; exit 3"), Some(b"hi"), None);
    assert_eq!(frames.last(), Some(&ExecFrame::Exit(3)));
    assert!(frames.contains(&ExecFrame::Stdout("aGk=".into())));
    assert!(frames.contains(&ExecFrame::Stderr("ZXJyCg==".into())));
    let killed = stream(sh("kill -9 $$"), None, None);
    assert_eq!(killed, [ExecFrame::Exit(137)]);
}

#[test]
fn the_timeout_kills_the_command_and_its_children() {
    let started = Instant::now();
    let frames = stream(
        sh("echo a; sleep 20 & sleep 20"),
        None,
        Some(Duration::from_millis(300)),
    );
    assert_eq!(frames.last(), Some(&ExecFrame::Exit(124)), "{frames:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn output_held_by_another_session_does_not_outlast_the_timeout() {
    // The background child stays alive holding stdout open after the parent
    // exits 5, so `exec::run` finishes at the timeout instead of waiting 15s
    // for EOF.
    let started = Instant::now();
    let frames = stream(
        sh("sleep 15 & echo up; exit 5"),
        None,
        Some(Duration::from_secs(1)),
    );
    assert_eq!(frames.last(), Some(&ExecFrame::Exit(5)), "{frames:?}");
    assert!(frames.contains(&ExecFrame::Stdout("dXAK".into())));
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_server_left_running_outlives_the_stream() {
    let file = std::env::temp_dir().join(format!("cua-init-server-{}", std::process::id()));
    let script = format!(
        "(sleep 2; echo log; echo log; echo alive > '{}') & exit 0",
        file.display()
    );
    let frames = stream(sh(&script), None, Some(Duration::from_millis(500)));
    assert_eq!(frames, [ExecFrame::Exit(0)]);
    let until = Instant::now() + Duration::from_secs(10);
    while !file.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    let alive = std::fs::remove_file(&file).is_ok();
    assert!(alive, "it died writing to a pipe nobody read");
}

#[test]
fn the_longest_timeout_is_no_timeout() {
    assert_eq!(deadline(Duration::from_secs(u64::MAX)), None);
    let frames = stream(sh("exit 0"), None, Some(Duration::from_millis(u64::MAX)));
    assert_eq!(frames, [ExecFrame::Exit(0)]);
    let long = stream(sh("exit 0"), None, Some(Duration::MAX));
    assert_eq!(long, [ExecFrame::Exit(0)]);
}

#[test]
fn a_reaped_pid_is_not_signalled() {
    let children = children();
    let child = children.spawn(&mut sh("exit 0"), |_| {}).unwrap();
    let pid = child.pid;
    assert!(
        children
            .wait(pid, deadline(Duration::from_secs(10)))
            .is_some()
    );
    // Would signal every process of the user, or its own group.
    for pid in [pid, 1, 0, -1] {
        children.signal(pid, 0);
    }
    assert_eq!(children.wait(pid, None), None, "forgotten, not awaited");
}

#[test]
fn commands_start_with_no_signal_blocked() {
    // The init blocks its shutdown signals; a workload must still get them.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    let frames = stream(sh("kill -TERM $$; exit 0"), None, None);
    assert_eq!(frames, [ExecFrame::Exit(143)]);
}
