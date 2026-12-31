// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! PTY processes on Windows, over ConPTY. The pseudo console and the process
//! are made here, not by a PTY crate or `std`: neither starts a process in a
//! pseudo console with a command line it did not quote itself, and the line of
//! a `cmd.exe /c` must arrive as typed ([`super::command_line`]).
//!
//! ConPTY hands out blocking pipe handles, so one thread pumps output and one
//! pumps input, each through a bounded channel. The pseudo console is closed
//! once the child exits ([`PtyMaster::close`]); that is what ends the output
//! pipe, since ConPTY keeps it open after the child is gone.

use std::collections::BTreeMap;
use std::ffi::{c_void, OsStr};
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::pin::Pin;
use std::process::ExitStatus;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::PollSender;
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Console::{COORD, HPCON};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
    STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

use super::spawn::SpawnSpec;

/// Largest chunk moved through either pipe at once.
const CHUNK: usize = 64 * 1024;
/// Chunks queued per direction (bounds memory at `QUEUE * CHUNK`).
const QUEUE: usize = 16;

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

type CreateFn = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizeFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type CloseFn = unsafe extern "system" fn(HPCON);

/// The pseudo console functions. Windows before 10 1809 has none, and an
/// import of them would keep the whole program from starting there.
struct Api {
    create: CreateFn,
    resize: ResizeFn,
    close: CloseFn,
}

fn api() -> io::Result<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        let kernel32 = wide("kernel32.dll");
        // SAFETY: the names are NUL-terminated, kernel32 is never unloaded,
        // and each type is the documented signature of its function.
        unsafe {
            let module = GetModuleHandleW(kernel32.as_ptr());
            if module.is_null() {
                return None;
            }
            type Any = unsafe extern "system" fn() -> isize;
            Some(Api {
                create: std::mem::transmute::<Any, CreateFn>(GetProcAddress(
                    module,
                    c"CreatePseudoConsole".as_ptr().cast(),
                )?),
                resize: std::mem::transmute::<Any, ResizeFn>(GetProcAddress(
                    module,
                    c"ResizePseudoConsole".as_ptr().cast(),
                )?),
                close: std::mem::transmute::<Any, CloseFn>(GetProcAddress(
                    module,
                    c"ClosePseudoConsole".as_ptr().cast(),
                )?),
            })
        }
    })
    .as_ref()
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "a terminal needs Windows 10 1809 or newer (ConPTY)",
        )
    })
}

fn check(what: &str, result: HRESULT) -> io::Result<()> {
    if result >= 0 {
        Ok(())
    } else {
        Err(other(format!("{what} failed: HRESULT {result:#010x}")))
    }
}

fn coord(cols: u16, rows: u16) -> COORD {
    let cell = |n: u16| n.clamp(1, i16::MAX as u16) as i16;
    COORD {
        X: cell(cols),
        Y: cell(rows),
    }
}

/// A pseudo console; dropping it closes it, which ends the programs in it.
struct PseudoConsole {
    api: &'static Api,
    handle: HPCON,
}

impl PseudoConsole {
    /// A console of this size, with the writer of its input and the reader of
    /// its output.
    fn new(cols: u16, rows: u16) -> io::Result<(Self, PipeWriter, PipeReader)> {
        let api = api()?;
        let (console_input, input) = io::pipe()?;
        let (output, console_output) = io::pipe()?;
        let mut handle: HPCON = 0;
        // No flags: with `PSEUDOCONSOLE_INHERIT_CURSOR` the console asks its
        // terminal for the cursor and waits, and a client may not be one.
        // SAFETY: both pipe ends are open for the call, which duplicates them.
        let result = unsafe {
            (api.create)(
                coord(cols, rows),
                console_input.as_raw_handle(),
                console_output.as_raw_handle(),
                0,
                &mut handle,
            )
        };
        check("CreatePseudoConsole", result)?;
        Ok((Self { api, handle }, input, output))
    }

    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        // SAFETY: the handle is open until `self` is dropped.
        let result = unsafe { (self.api.resize)(self.handle, coord(cols, rows)) };
        check("ResizePseudoConsole", result)
    }

    /// Starts `spec` in this console.
    fn spawn(&self, spec: &SpawnSpec) -> io::Result<(Process, u32)> {
        let program = find_program(spec);
        let mut line = wide_checked(super::command_line::command_line(
            &program
                .as_ref()
                .map_or(spec.command.as_str().into(), |p| p.to_string_lossy()),
            &spec.command,
            &spec.args,
        ))?;
        let program = program.map(wide_checked).transpose()?;
        let cwd = wide_checked(&spec.cwd)?;
        let env = environment_block(&spec.env)?;
        let mut attributes = Attributes::with_console(self.handle)?;

        // SAFETY: both are plain C structs for which all zeroes is valid.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        // Its std handles stay null, for the console to fill in. Without the
        // flag the child gets the agent's own when those are redirected (to a
        // log, say), and writes there: microsoft/terminal#11276.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.lpAttributeList = attributes.as_mut_ptr();
        // Without a program Windows looks for the first word of the line.
        // SAFETY: the strings are NUL-terminated, the environment ends with
        // two NULs, and everything pointed to outlives the call.
        let started = unsafe {
            CreateProcessW(
                program.as_ref().map_or(null(), |p| p.as_ptr()),
                line.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                env.as_ptr().cast(),
                cwd.as_ptr(),
                (&raw const startup).cast(),
                &mut info,
            )
        };
        if started == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful call returns two handles that are ours to close.
        let (process, _thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(info.hProcess),
                OwnedHandle::from_raw_handle(info.hThread),
            )
        };
        Ok((Process(process), info.dwProcessId))
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        // SAFETY: the handle is open and not used after this.
        unsafe { (self.api.close)(self.handle) };
    }
}

/// The attribute list that puts a new process in a pseudo console.
struct Attributes {
    // `usize` for the alignment of the pointers in it.
    list: Vec<usize>,
}

impl Attributes {
    fn with_console(console: HPCON) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: a null list only asks for the size, which "fails".
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes) };
        let mut list = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        // SAFETY: `list` has the size asked for.
        if unsafe { InitializeProcThreadAttributeList(list.as_mut_ptr().cast(), 1, 0, &mut bytes) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        // Dropped (deleted) from here on, on an error too.
        let mut this = Self { list };
        // SAFETY: the list is initialized; for this attribute the value is the
        // console handle itself, not a pointer to it.
        let set = unsafe {
            UpdateProcThreadAttribute(
                this.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as *const c_void,
                size_of::<HPCON>(),
                null_mut(),
                null(),
            )
        };
        if set == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(this)
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.list.as_mut_ptr().cast()
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: the list was initialized.
        unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
    }
}

/// A process handle.
struct Process(OwnedHandle);

impl Process {
    /// Blocks until the process ends; its exit code.
    fn wait(&self) -> io::Result<u32> {
        let mut code = 0;
        // SAFETY: the handle is open and has the full access of its creator.
        unsafe {
            if WaitForSingleObject(self.0.as_raw_handle(), INFINITE) != WAIT_OBJECT_0
                || GetExitCodeProcess(self.0.as_raw_handle(), &mut code) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(code)
    }

    fn kill(&self) -> io::Result<()> {
        // SAFETY: as in `wait`.
        if unsafe { TerminateProcess(self.0.as_raw_handle(), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// [`wide`], refusing a NUL that would cut the string short.
fn wide_checked(s: impl AsRef<OsStr>) -> io::Result<Vec<u16>> {
    if s.as_ref().encode_wide().any(|c| c == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a command, its arguments, environment and directory cannot contain NUL",
        ));
    }
    Ok(wide(s))
}

/// `KEY=value` strings, sorted by name without regard to case as Windows
/// expects, each ending with a NUL and the block with one more. Of names that
/// differ only in case, the last is kept.
fn environment_block(env: &BTreeMap<String, String>) -> io::Result<Vec<u16>> {
    let sorted: BTreeMap<String, (&String, &String)> = env
        .iter()
        .map(|(key, value)| (key.to_uppercase(), (key, value)))
        .collect();
    let mut block = Vec::new();
    for (key, value) in sorted.values() {
        block.extend(wide_checked(format!("{key}={value}"))?);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

/// The file of the program `spec` names, as it is or with one of the PATHEXT
/// extensions: a path from the directory the process starts in, a bare name on
/// the PATH it gets. `None` leaves the search to Windows.
fn find_program(spec: &SpawnSpec) -> Option<PathBuf> {
    let var = |name: &str| {
        spec.env
            .iter()
            .rfind(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let dirs: Vec<PathBuf> = if spec.command.contains(['\\', '/', ':']) {
        vec![spec.cwd.clone()]
    } else {
        std::env::split_paths(var("PATH").unwrap_or_default())
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect()
    };
    let extensions = var("PATHEXT").unwrap_or(".EXE");
    dirs.iter()
        .flat_map(|dir| {
            [""].into_iter()
                .chain(extensions.split(';'))
                .map(move |ext| dir.join(format!("{}{ext}", spec.command)))
        })
        // Not `is_file`: that fails on the links of Store apps (`python.exe`).
        .find(|path| std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_dir()))
}

/// A child running under ConPTY.
pub struct ConPtyChild {
    process: Arc<Process>,
    exit: Option<oneshot::Receiver<io::Result<ExitStatus>>>,
}

impl ConPtyChild {
    /// Waits for exit. Cancel-safe: dropping the future keeps the result.
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        let Some(exit) = self.exit.as_mut() else {
            return Err(other("process was already waited for"));
        };
        let result = exit
            .await
            .unwrap_or_else(|_| Err(other("ConPTY wait thread ended")));
        self.exit = None;
        result
    }

    /// Terminates the process (`TerminateProcess`).
    pub fn start_kill(&mut self) -> io::Result<()> {
        self.process.kill()
    }
}

struct PendingOutput {
    rx: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    pos: usize,
}

struct Inner {
    /// `None` once closed.
    console: Mutex<Option<PseudoConsole>>,
    output: Mutex<PendingOutput>,
    input: Mutex<PollSender<Vec<u8>>>,
}

/// The ConPTY side shared by the reader, the writer and resize.
#[derive(Clone)]
pub struct PtyMaster {
    inner: Arc<Inner>,
}

impl PtyMaster {
    /// Sets the console size (ConPTY has no size in pixels).
    pub fn resize(&self, cols: u16, rows: u16, _px_w: u16, _px_h: u16) -> io::Result<()> {
        let console = self.inner.console.lock().expect("pty console lock");
        let Some(console) = console.as_ref() else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the pseudo console is closed",
            ));
        };
        console.resize(cols, rows)
    }

    /// Closes the pseudo console so the output pipe reaches EOF. May block
    /// while ConPTY flushes; call it off the async runtime.
    pub fn close(&self) {
        let console = self.inner.console.lock().expect("pty console lock").take();
        drop(console);
    }
}

impl AsyncRead for PtyMaster {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut pending = self.inner.output.lock().expect("pty output lock");
        loop {
            if pending.pos < pending.chunk.len() {
                let n = buf.remaining().min(pending.chunk.len() - pending.pos);
                let start = pending.pos;
                buf.put_slice(&pending.chunk[start..start + n]);
                pending.pos += n;
                return Poll::Ready(Ok(()));
            }
            match pending.rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => {
                    pending.chunk = chunk;
                    pending.pos = 0;
                }
                // Reader thread ended: EOF.
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for PtyMaster {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let mut input = self.inner.input.lock().expect("pty input lock");
        match input.poll_reserve(cx) {
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(_)) => return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
            Poll::Pending => return Poll::Pending,
        }
        let n = data.len().min(CHUNK);
        input
            .send_item(data[..n].to_vec())
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn read_loop(mut reader: PipeReader, tx: mpsc::Sender<Vec<u8>>) {
    let mut buf = vec![0u8; CHUNK];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if tx.blocking_send(buf[..n].to_vec()).is_err() {
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn write_loop(mut writer: PipeWriter, mut rx: mpsc::Receiver<Vec<u8>>) {
    while let Some(chunk) = rx.blocking_recv() {
        if writer
            .write_all(&chunk)
            .and_then(|()| writer.flush())
            .is_err()
        {
            return;
        }
    }
}

fn thread(name: &str, body: impl FnOnce() + Send + 'static) -> io::Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .map(drop)
}

/// Spawns `spec` under a new pseudo console. Running as another user is not
/// supported (see `lookup_user`), so `spec.switch_user` is ignored.
pub fn spawn(spec: &SpawnSpec) -> io::Result<(ConPtyChild, u32, PtyMaster)> {
    use std::os::windows::process::ExitStatusExt as _;

    let (cols, rows, _, _) = spec.pty.unwrap_or((80, 24, 0, 0));
    let (console, input, output) = PseudoConsole::new(cols, rows)?;
    let (out_tx, out_rx) = mpsc::channel(QUEUE);
    let (in_tx, in_rx) = mpsc::channel(QUEUE);
    thread("cua-conpty-out", move || read_loop(output, out_tx))?;
    thread("cua-conpty-in", move || write_loop(input, in_rx))?;

    let (process, pid) = console.spawn(spec)?;
    let process = Arc::new(process);
    let (exit_tx, exit_rx) = oneshot::channel();
    let waiting = process.clone();
    let waited = thread("cua-conpty-wait", move || {
        let _ = exit_tx.send(waiting.wait().map(ExitStatus::from_raw));
    });
    if let Err(error) = waited {
        let _ = process.kill();
        return Err(error);
    }
    let master = PtyMaster {
        inner: Arc::new(Inner {
            console: Mutex::new(Some(console)),
            output: Mutex::new(PendingOutput {
                rx: out_rx,
                chunk: Vec::new(),
                pos: 0,
            }),
            input: Mutex::new(PollSender::new(in_tx)),
        }),
    };
    Ok((
        ConPtyChild {
            process,
            exit: Some(exit_rx),
        },
        pid,
        master,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_found_from_its_directory_or_the_path_it_gets() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("tool.exe"), "").unwrap();
        let find = |command: &str, path: &str| {
            find_program(&SpawnSpec {
                command: command.into(),
                args: Vec::new(),
                env: [("Path".to_string(), path.to_string())].into(),
                cwd: dir.path().into(),
                switch_user: None,
                stdin: false,
                pty: None,
            })
            .map(|p| std::fs::canonicalize(p).unwrap())
        };
        let tool = Some(std::fs::canonicalize(bin.join("tool.exe")).unwrap());
        let on_path = bin.to_str().unwrap();
        assert_eq!(find("tool", on_path), tool);
        assert_eq!(find("tool.exe", on_path), tool);
        assert_eq!(find(r"bin\tool.exe", ""), tool);
        assert_eq!(find("bin/tool", ""), tool);
        assert_eq!(find(bin.join("tool.exe").to_str().unwrap(), ""), tool);
        // Left to Windows, which looks in System32 for `cmd.exe`.
        assert_eq!(find("tool.exe", ""), None);
        assert_eq!(find("bin", dir.path().to_str().unwrap()), None);
    }
}
