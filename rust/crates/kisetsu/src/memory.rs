//! Keeping the memory of a program that waits most of the day small.

/// Has every thread share one heap. By default glibc gives each thread its own, and each keeps the
/// memory it once needed. Call it before any thread starts.
#[allow(unsafe_code)]
pub fn share_one_heap() {
    // SAFETY: it only sets a number in the allocator, and no other thread runs yet.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
}
