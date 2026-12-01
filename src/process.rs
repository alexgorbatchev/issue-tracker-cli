//! What a run inherits from whoever started it, and what it passes on.

use std::{ffi::OsStr, process::Command};

#[cfg(unix)]
static INHERITED: std::sync::OnceLock<rustix::process::Rlimit> = std::sync::OnceLock::new();

/// Undo inherited settings that would break the run: an ignored SIGCHLD, which loses the
/// exit status of every child, and a low limit on open files.
pub fn prepare() {
    #[cfg(unix)]
    {
        use signal_hook::{consts::SIGCHLD, flag};
        // Only having a handler matters. Without one the run goes on as it can.
        let _ = flag::register(SIGCHLD, std::sync::Arc::default());
        raise_file_limit();
    }
}

#[cfg(unix)]
fn raise_file_limit() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let inherited = getrlimit(Resource::Nofile);
    let maximum = inherited.maximum.unwrap_or(u64::MAX).saturating_sub(1);
    // macOS refuses more than this for one process.
    let maximum = if cfg!(target_os = "macos") {
        maximum.min(10_240)
    } else {
        maximum
    };
    if inherited.current.is_none_or(|current| current >= maximum) {
        return;
    }
    let raised = Rlimit {
        current: Some(maximum),
        ..inherited
    };
    if setrlimit(Resource::Nofile, raised).is_ok() {
        let _ = INHERITED.set(inherited);
    }
}

/// A program to run, with the limits this run was started with.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut command = Command::new(program);
    #[cfg(unix)]
    if let Some(inherited) = INHERITED.get() {
        use rustix::process::{Resource, setrlimit};
        use std::os::unix::process::CommandExt;
        // SAFETY: the closure makes one system call with a value it owns. It neither
        // allocates nor takes a lock, so it may run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                // A child with a higher limit than asked for still works.
                let _ = setrlimit(Resource::Nofile, *inherited);
                Ok(())
            });
        }
    }
    command
}
