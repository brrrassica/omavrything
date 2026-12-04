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
}
