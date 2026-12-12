//! Process hardening for headless runs. A confined run may give the model a shell whose
//! commands run as the same user as re; those commands must not read the provider token from
//! re's own process. On Linux, a non-dumpable process's `/proc/<pid>/` files (environ, mem,
//! cmdline) belong to root, and no process of the same user may ptrace it, so the token in its
//! environment or memory is out of their reach. Children start dumpable again (execve resets
//! the flag), so nothing re runs changes.
//!
//! Limits: a token *file* stays readable by a same-user command unless an outer sandbox denies
//! it (the worker's zwinger profile does); macOS has no equivalent call.

/// Make this process non-dumpable (Linux). Elsewhere a no-op that reports `false`.
pub fn not_dumpable() -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl with PR_SET_DUMPABLE only changes this process's dumpable flag.
        unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(test)]
#[path = "harden_tests.rs"]
mod tests;
