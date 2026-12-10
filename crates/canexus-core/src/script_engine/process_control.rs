//! OS process control owned exclusively by the script supervisor.
//!
//! Linux signals the original process group before reaping its leader, which
//! anchors the numeric group ID against PID reuse. This is not a sandbox and
//! cannot contain descendants that leave the group.

use std::io;
use std::process::{Child, Command, ExitStatus};

pub(super) fn spawn(command: &mut Command) -> io::Result<Child> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command.spawn()
}

#[cfg(target_os = "linux")]
fn group_id(child: &Child) -> io::Result<rustix::process::Pid> {
    i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| io::Error::other("invalid worker process group ID"))
}

#[cfg(target_os = "linux")]
fn kill_group(child: &Child) -> io::Result<()> {
    use rustix::io::Errno;
    use rustix::process::{kill_process_group, Signal};
    match kill_process_group(group_id(child)?, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn kill(child: &mut Child) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    kill_group(child)?;
    // Also terminate the direct child if it has left the original group.
    child.kill()
}

pub(super) fn try_wait(child: &mut Child) -> io::Result<Option<ExitStatus>> {
    #[cfg(target_os = "linux")]
    {
        use rustix::io::Errno;
        use rustix::process::{waitid, WaitId, WaitIdOptions};

        // std Child::try_wait reaps immediately. Observe the exit first, leaving
        // the PID reserved while we signal descendants in the original group.
        // Only this supervisor may wait on its direct child.
        let status = loop {
            match waitid(
                WaitId::Pid(group_id(child)?),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ) {
                Err(Errno::INTR) => continue,
                result => break result?,
            }
        };
        if status.is_none() {
            return Ok(None);
        }
        kill_group(child)?;
        child.wait().map(Some)
    }
    #[cfg(not(target_os = "linux"))]
    child.try_wait()
}
