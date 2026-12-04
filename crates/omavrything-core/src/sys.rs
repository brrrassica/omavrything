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
