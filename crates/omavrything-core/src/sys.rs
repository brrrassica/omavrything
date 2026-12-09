//! Safe wrappers for the handful of libc identity calls used across crates.
//!
//! `geteuid`/`getegid` are single syscalls with no preconditions, so wrapping
//! them here concentrates the (trivial) FFI `unsafe` in one documented place
//! and lets every call site stay in safe code. Callers never need `libc` for
//! identity checks.

/// The effective user id of this process.
pub fn current_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// The effective group id of this process.
pub fn current_gid() -> u32 {
    // SAFETY: `getegid` has no preconditions and cannot fail.
    unsafe { libc::getegid() }
}

/// Whether this process runs with an effective uid of 0.
pub fn running_as_root() -> bool {
    current_uid() == 0
}

/// Set the process-wide file-creation umask and return the previous one.
///
/// Callers use this to pin a file's mode at creation time (`umask 0` around an
/// `open`) rather than inheriting whatever umask the process happens to have.
pub fn set_umask(mask: u32) -> u32 {
    // SAFETY: `umask` has no preconditions and cannot fail.
    unsafe { libc::umask(mask) }
}

/// The number of CPUs the kernel has online, ignoring any cgroup CPU quota.
///
/// `std::thread::available_parallelism` respects the cgroup quota, so under a
/// tight `CPUQuota` it reports 1 and a caller sizing an I/O-bound worker pool
/// from it collapses the pool to a single thread. The kernel's online-CPU list
/// is the quota-blind count, the right basis for a pool whose threads mostly
/// block on I/O (the quota still bounds their aggregate CPU).
///
/// Returns `None` when the list cannot be read or parsed (non-Linux, unusual
/// mounts), so the caller can fall back to `available_parallelism`.
pub fn online_cpus() -> Option<usize> {
    let text = std::fs::read_to_string("/sys/devices/system/cpu/online").ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let mut total = 0usize;
    for range in text.split(',') {
        // Each entry is a single CPU ("3") or an inclusive range ("0-7").
        let mut parts = range.splitn(2, '-');
        let first: u32 = parts.next()?.trim().parse().ok()?;
        let last = match parts.next() {
            Some(end) => end.trim().parse::<u32>().ok()?,
            None => first,
        };
        // The kernel never writes a descending range; a malformed one is a
        // signal to fall back rather than guess.
        if last < first {
            return None;
        }
        total += (last - first + 1) as usize;
    }
    Some(total)
}

/// glibc `malloc_trim(0)`: return free heap memory at the top of the main
/// arena to the OS. A best-effort hint, always `false` on non-glibc targets.
pub fn malloc_trim() -> bool {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: `malloc_trim` has no preconditions.
        unsafe { libc::malloc_trim(0) != 0 }
    }
    #[cfg(not(target_env = "gnu"))]
    {
        false
    }
}

/// glibc `mallopt`: set one allocator tunable, returns 1 on success.
/// Always 0 on non-glibc targets. `param` must be one of libc's `M_*` values.
pub fn mallopt(param: i32, value: i32) -> i32 {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: `mallopt` has no preconditions for the documented `M_*` options.
        unsafe { libc::mallopt(param, value) }
    }
    #[cfg(not(target_env = "gnu"))]
    {
        let _ = (param, value);
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_accessors_agree() {
        let uid = current_uid();
        assert_eq!(running_as_root(), uid == 0);
        let _ = current_gid();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn online_cpus_matches_available_parallelism_on_an_unquotaed_process() {
        // Tests do not run under a CPU quota, so the quota-blind online count
        // must be at least `available_parallelism` (which also respects CPU
        // affinity). It may be larger (affinity or sandbox constraints).
        let online = online_cpus().expect("/sys/devices/system/cpu/online is readable on Linux");
        let parallelism = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        assert!(
            online >= parallelism,
            "online {online} < parallelism {parallelism}"
        );
    }
}
