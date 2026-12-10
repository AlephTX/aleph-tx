#[cfg(unix)]
use std::os::fd::{OwnedFd, RawFd};

pub(crate) fn configure_owner_fd_for_child(feeder: &mut tokio::process::Command) {
    for key in [
        "ALEPH_LOCAL_OWNER_FD",
        "ALEPH_SHM",
        "ALEPH_FEEDER_PUBLIC_ONLY",
    ] {
        feeder.env_remove(key);
    }
    #[cfg(unix)]
    if let Ok(raw) = std::env::var("ALEPH_LOCAL_OWNER_FD")
        && let Ok(fd) = raw.trim().parse::<RawFd>()
        && fd >= 3
    {
        // SAFETY: Runs post-fork in the child process right before execve(feeder-app); closing
        // the inherited `.owner` lock FD releases feeder-app from holding the launcher flock
        // while keeping the parent strategy's copy open.
        unsafe {
            feeder.pre_exec(move || {
                use std::os::fd::FromRawFd;
                let _ = OwnedFd::from_raw_fd(fd);
                Ok(())
            });
        }
    }
}
