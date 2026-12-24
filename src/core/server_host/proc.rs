//! The `echo-rust-server` child process: piped stdin/stdout/stderr for live commands
//! (`frame-hz`, `servers`, `drain`) and log capture, hidden without a console window on
//! Windows, and tied to a Windows Job Object (or Unix process group) so it never survives
//! the supervisor exiting.

use std::io::Write;
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};

use anyhow::{Context, Result};

/// A running `echo-rust-server` process.
pub struct ServerProc {
    child: Child,
    stdin: Option<ChildStdin>,
    #[cfg(windows)]
    job: win::Job,
}

impl ServerProc {
    /// Spawns `exe` with `args`, working directory `cwd`, and environment variables `env`.
    pub fn spawn(
        exe: &Path,
        args: &[String],
        cwd: &Path,
        env: &[(&str, String)],
    ) -> Result<ServerProc> {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .current_dir(cwd)
            .env("NO_COLOR", "1")
            .env_remove("ERS_REPLAY_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
            let mut child = cmd
                .spawn()
                .with_context(|| format!("couldn't start {}", exe.display()))?;
            let stdin = child.stdin.take();
            Ok(ServerProc { child, stdin })
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
            let job = win::Job::new()?;
            let mut child = cmd
                .spawn()
                .with_context(|| format!("couldn't start {}", exe.display()))?;
            job.assign(&child);
            let stdin = child.stdin.take();
            Ok(ServerProc { child, stdin, job })
        }
    }

    /// Takes stdout and stderr handles once so reader threads can pump them.
    pub fn take_output(&mut self) -> Option<(ChildStdout, ChildStderr)> {
        Some((self.child.stdout.take()?, self.child.stderr.take()?))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Sends one command line to `echo-rust-server`'s stdin (`frame-hz 180`, `servers 4 4`,
    /// `drain`, etc.). Returns `false` if stdin is closed or the write fails.
    pub fn send_line(&mut self, line: &str) -> bool {
        let Some(w) = &mut self.stdin else {
            return false;
        };
        if writeln!(w, "{line}").and_then(|_| w.flush()).is_ok() {
            true
        } else {
            self.stdin = None;
            false
        }
    }

    /// Its exit status if it has exited.
    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Terminates the server process (and any child processes on Windows/Unix).
    pub fn kill(&mut self) {
        self.stdin = None;
        #[cfg(unix)]
        {
            #[cfg(target_os = "linux")]
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
            let _ = self.child.kill();
        }
        #[cfg(windows)]
        {
            self.job.terminate();
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Drop for ServerProc {
    fn drop(&mut self) {
        if self.try_wait().is_none() {
            self.kill();
        }
    }
}

#[cfg(windows)]
mod win {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// A Job Object that terminates its processes when closed (if the supervisor exits).
    pub struct Job(HANDLE);

    unsafe impl Send for Job {}

    impl Job {
        pub fn new() -> anyhow::Result<Job> {
            let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if h.is_null() {
                anyhow::bail!("couldn't create a job object");
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            unsafe {
                SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
            }
            Ok(Job(h))
        }

        pub fn assign(&self, child: &std::process::Child) {
            use std::os::windows::io::AsRawHandle;
            let ok = unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE) };
            if ok == 0 {
                tracing::warn!("server host: couldn't assign Echo-RS to job object");
            }
        }

        pub fn terminate(&self) {
            unsafe { TerminateJobObject(self.0, 1) };
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }
}
