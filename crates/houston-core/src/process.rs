//! Bounded capture for non-interactive commands. Never use for a Claude session.

use std::io::{self, Read};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[cfg(windows)]
mod windows;

/// Read at most `limit` bytes, rejecting excess rather than retaining it.
pub fn read_bounded(reader: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::other(format!("output exceeded {limit} bytes")));
    }
    Ok(bytes)
}

/// Capture stdout and stderr independently, with one deadline for the command
/// and its pipes. Failure terminates the child tree and reaps the direct child.
pub fn output(cmd: &mut Command, timeout: Duration, limit: usize) -> io::Result<Output> {
    run(cmd, timeout, limit, true)
}

/// How long the output of a command that has exited may keep arriving when
/// something it left behind still holds its pipes (`output_detached`).
const DRAIN: Duration = Duration::from_millis(1500);

/// `output` for a command whose job is to leave something running after it
/// exits — `claude --bg`, which may have to START the background service the
/// session lives in, as its own descendant.
///
/// `output` cannot run it: its kill-on-close job (Windows) and process-group
/// kill (Unix) reach every descendant, and would take that service down the
/// moment the command returned. Here nothing outlives the call by our hand: no
/// job, a process group of its own (so a kill aimed at the caller's group does
/// not reach it), and, on Windows, a breakaway from whatever job the CALLER is
/// in when that job allows it. What is kept is the bound: the deadline and the
/// output limit hold as in `output`, and on a timeout the direct child — only
/// it — is killed and reaped.
///
/// A descendant that inherited the pipes would hold them open for as long as it
/// lives, so once the command has exited its output is what arrived within
/// `DRAIN`, rather than whatever arrives before the deadline.
pub fn output_detached(cmd: &mut Command, timeout: Duration, limit: usize) -> io::Result<Output> {
    run(cmd, timeout, limit, false)
}

/// A pipe's progress, sent by its reader thread.
enum Piece {
    Bytes(bool, Vec<u8>),
    End(bool, io::Result<()>),
}

/// Forward a pipe in pieces, failing once it passes `limit`. Pieces rather
/// than one buffer at EOF, so a caller that stops waiting for EOF
/// (`output_detached`) still has what was said.
fn forward(mut reader: impl Read, limit: usize, is_err: bool, tx: mpsc::Sender<Piece>) {
    let mut total = 0usize;
    let mut buf = [0u8; 8192];
    let end = loop {
        match reader.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                total += n;
                if total > limit {
                    break Err(io::Error::other(format!("output exceeded {limit} bytes")));
                }
                if tx.send(Piece::Bytes(is_err, buf[..n].to_vec())).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    let _ = tx.send(Piece::End(is_err, end));
}

fn spawn(cmd: &mut Command, contain: bool) -> io::Result<Child> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const ERROR_ACCESS_DENIED: i32 = 5;
        if contain {
            // Suspended until it is assigned to our job.
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
        } else {
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);
            match cmd.spawn() {
                // A job that does not allow breakaway refuses the flag outright;
                // staying in it is the best that is left.
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => cmd.creation_flags(CREATE_NO_WINDOW),
                other => return other,
            };
        }
    }
    let _ = contain;
    cmd.spawn()
}

fn run(cmd: &mut Command, timeout: Duration, limit: usize, contain: bool) -> io::Result<Output> {
    let mut child = spawn(cmd, contain)?;
    #[cfg(windows)]
    let job = if contain {
        match windows::Job::attach_and_resume(&child) {
            Ok(job) => Some(job),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    } else {
        None
    };
    let (tx, rx) = mpsc::channel();
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let err_tx = tx.clone();
    std::thread::spawn(move || forward(stdout, limit, false, tx));
    std::thread::spawn(move || forward(stderr, limit, true, err_tx));
    let deadline = Instant::now() + timeout;
    let result = (|| {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (mut out_end, mut err_end) = (false, false);
        let mut status = None;
        let mut exited_at: Option<Instant> = None;
        loop {
            while let Ok(piece) = rx.try_recv() {
                match piece {
                    Piece::Bytes(false, b) => out.extend_from_slice(&b),
                    Piece::Bytes(true, b) => err.extend_from_slice(&b),
                    Piece::End(is_err, end) => {
                        end?;
                        if is_err {
                            err_end = true;
                        } else {
                            out_end = true;
                        }
                    }
                }
            }
            if status.is_none() {
                status = child.try_wait()?;
                if status.is_some() {
                    exited_at = Some(Instant::now());
                }
            }
            if let Some(status) = status {
                let drained = !contain && exited_at.is_some_and(|t| t.elapsed() >= DRAIN);
                if (out_end && err_end) || drained {
                    return Ok(Output { status, stdout: out, stderr: err });
                }
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "command timed out"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    })();
    if contain {
        // Closing the job terminates descendants even when their parent has exited.
        #[cfg(windows)]
        drop(job);
        kill_tree(&mut child);
    } else {
        // Only the direct child, and only if it is still there: what it left
        // running is the point of the call.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    // SAFETY: the child was created in its own process group. A negative pid
    // targets that group, including descendants holding our output pipes open.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    // Re-enter only this test in a child process; never invoke installed apps.
    #[test]
    #[allow(clippy::zombie_processes)] // Deliberate orphan; the enclosing job test must reap it.
    fn command_fixture() {
        let Ok(mode) = std::env::var("HOUSTON_PROCESS_FIXTURE") else {
            return;
        };
        if mode == "flood" {
            use io::Write;
            loop {
                let _ = io::stdout().write_all(&[b'x'; 8192]);
            }
        }
        if mode == "tree" {
            let mut child = fixture("sleep").spawn().unwrap();
            let path = std::env::var("HOUSTON_PROCESS_PID").unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            while !std::path::Path::new(&path).exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            // Intentionally orphan the fixture to exercise descendant cleanup.
            if !std::path::Path::new(&path).exists() {
                let _ = child.kill();
                let _ = child.wait();
            }
            return;
        }
        if mode == "daemon" {
            // What `claude --bg` may do: start something that outlives it (and
            // that inherited its pipes), say so, and exit.
            let _child = fixture("sleep").spawn().unwrap();
            let path = std::env::var("HOUSTON_PROCESS_PID").unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            while !std::path::Path::new(&path).exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("backgrounded");
            return;
        }
        if mode == "sleep" {
            if let Ok(path) = std::env::var("HOUSTON_PROCESS_PID") {
                std::fs::write(path, std::process::id().to_string()).unwrap();
            }
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    fn fixture(mode: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "process::tests::command_fixture", "--nocapture"])
            .env("HOUSTON_PROCESS_FIXTURE", mode);
        cmd
    }

    #[test]
    fn oversized_output_is_rejected_while_the_writer_is_running() {
        let start = Instant::now();
        let err = output(&mut fixture("flood"), Duration::from_secs(10), 1024).unwrap_err();
        assert!(err.to_string().contains("exceeded"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(8));
        assert!(read_bounded(&b"12345"[..], 4).is_err());
        assert_eq!(read_bounded(&b"1234"[..], 4).unwrap(), b"1234");
    }

    #[cfg(windows)]
    #[test]
    fn descendants_are_killed_even_after_their_parent_exits() {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, WAIT_OBJECT_0},
            System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
        };
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("descendant-pid");
        let mut cmd = fixture("tree");
        cmd.env("HOUSTON_PROCESS_PID", &pid_path);
        assert_eq!(
            output(&mut cmd, Duration::from_secs(2), 4096)
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let pid: u32 = std::fs::read_to_string(pid_path).unwrap().parse().unwrap();
        // SAFETY: handle is checked and closed once; only wait access is requested.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if !handle.is_null() {
                let state = WaitForSingleObject(handle, 5000);
                CloseHandle(handle);
                assert_eq!(state, WAIT_OBJECT_0, "orphaned descendant survived");
            }
        }
    }

    fn alive(pid: &str) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let out = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .creation_flags(0x0800_0000)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).contains(pid)
        }
        #[cfg(unix)]
        Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().unwrap().success()
    }

    fn kill_pid(pid: &str) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = Command::new("taskkill").args(["/F", "/PID", pid]).creation_flags(0x0800_0000).output();
        }
        #[cfg(unix)]
        let _ = Command::new("kill").args(["-9", pid]).status();
    }

    /// B3: what a detached command leaves running survives the call, its
    /// answer still comes back although the survivor holds the pipes, and the
    /// call does not wait for the deadline to give it.
    #[test]
    fn a_detached_command_leaves_its_descendants_running() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("descendant-pid");
        let mut cmd = fixture("daemon");
        cmd.env("HOUSTON_PROCESS_PID", &pid_path);
        let start = Instant::now();
        let out = output_detached(&mut cmd, Duration::from_secs(30), 64 << 10).unwrap();
        let pid = std::fs::read_to_string(&pid_path).unwrap();
        let survived = alive(&pid);
        kill_pid(&pid);
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains("backgrounded"), "{out:?}");
        assert!(start.elapsed() < Duration::from_secs(20), "the held pipes must not hold the call");
        assert!(survived, "the service the command started was killed with it");
    }

    #[test]
    fn a_detached_command_is_still_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let mut cmd = fixture("sleep");
        cmd.env("HOUSTON_PROCESS_PID", &pid_path);
        let err = output_detached(&mut cmd, Duration::from_secs(1), 4096).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let pid = std::fs::read_to_string(pid_path).expect("child reached its sleep");
        assert!(!alive(&pid), "the direct child is killed on a timeout");
        let err = output_detached(&mut fixture("flood"), Duration::from_secs(10), 1024).unwrap_err();
        assert!(err.to_string().contains("exceeded"), "{err}");
    }

    #[test]
    fn timeout_reaps_the_process() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let mut cmd = fixture("sleep");
        cmd.env("HOUSTON_PROCESS_PID", &pid_path);
        let err = output(&mut cmd, Duration::from_secs(1), 4096).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let pid = std::fs::read_to_string(pid_path).expect("child reached its sleep");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let out = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                .creation_flags(0x0800_0000)
                .output()
                .unwrap();
            assert!(!String::from_utf8_lossy(&out.stdout).contains(&pid));
        }
        #[cfg(unix)]
        assert!(!Command::new("kill")
            .args(["-0", &pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success());
    }
}
