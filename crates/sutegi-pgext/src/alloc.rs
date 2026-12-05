//! The global allocator: the system allocator, plus PostgreSQL's
//! out-of-memory hook.
//!
//! When an allocation fails, Rust aborts the process. A backend killed by
//! `SIGABRT` is a crash to PostgreSQL: the postmaster terminates every
//! session and replays WAL, so one query asking a Rust function for too much
//! memory would take the whole server down. The C runtime's `_PG_init`
//! registers a hook that raises `FATAL` instead: only this session ends,
//! through PostgreSQL's normal exit path. Before the hook is registered (unit
//! tests, the `sutegi` CLI) a failure aborts as usual.
//!
//! `ereport` is only legal on the backend's own thread — PostgreSQL is not
//! thread-safe, and `FATAL` runs `proc_exit` under the backend's feet. So the
//! hook is armed only on the thread that ran `_PG_init` (the backend's main
//! thread; a preloaded library's flag survives the postmaster's `fork`, which
//! copies the forking thread). An allocation failure on any thread an
//! extension spawns itself gets std's default instead: abort.
//!
//! An extension crate can't define its own `#[global_allocator]` next to this
//! one.
#![allow(
    unsafe_code,
    reason = "a GlobalAlloc implementation is unsafe by definition"
)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::OnceLock;

static OOM_HOOK: OnceLock<extern "C" fn(usize)> = OnceLock::new();

thread_local! {
    // `const`-initialised with no destructor, so reading it never allocates —
    // it is read from inside the allocator.
    static IS_BACKEND_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Called by the C runtime's `_PG_init`, on the backend's thread, with the
/// function that raises `FATAL`. Marks the calling thread as the one the hook
/// may run on; a second registration of a different hook is ignored.
#[unsafe(no_mangle)]
pub extern "C" fn sutegi_pgext_on_load(oom: extern "C" fn(usize)) {
    let _first_wins = OOM_HOOK.set(oom);
    IS_BACKEND_THREAD.with(|b| b.set(true));
}

/// Hand a failed allocation to PostgreSQL — only on the backend thread.
/// Anywhere else this returns, the allocator returns null, and std's
/// `handle_alloc_error` aborts as it would without PostgreSQL.
fn out_of_memory(size: usize) {
    let on_backend = IS_BACKEND_THREAD.try_with(Cell::get).unwrap_or(false);
    if on_backend && let Some(hook) = OOM_HOOK.get() {
        hook(size);
    }
}

struct PgAwareAllocator;

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged, so `System`'s guarantees carry over. The hook only runs when
// `System` already failed and only on the backend thread, where `ereport`
// is legal and does not return; otherwise null goes back to the caller,
// which is `GlobalAlloc`'s documented failure signal.
unsafe impl GlobalAlloc for PgAwareAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged; the caller upholds `alloc`'s contract.
        let p = unsafe { System.alloc(layout) };
        if p.is_null() {
            out_of_memory(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let p = unsafe { System.alloc_zeroed(layout) };
        if p.is_null() {
            out_of_memory(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded unchanged; `ptr` came from this allocator, i.e.
        // from `System`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forwarded unchanged.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if p.is_null() {
            out_of_memory(new_size);
        }
        p
    }
}

#[global_allocator]
static GLOBAL: PgAwareAllocator = PgAwareAllocator;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);

    /// Stands in for `sx_oom`; unlike it, returns, so the test can observe.
    extern "C" fn counting_hook(_size: usize) {
        HOOK_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    /// `ereport(FATAL)` is only legal on the backend's own thread. A Rust
    /// worker thread that runs out of memory must abort as std would, never
    /// call into PostgreSQL.
    #[test]
    fn oom_hook_fires_only_on_the_thread_that_loaded_it() {
        sutegi_pgext_on_load(counting_hook);
        std::thread::spawn(|| out_of_memory(1))
            .join()
            .expect("worker thread");
        assert_eq!(HOOK_CALLS.load(Ordering::SeqCst), 0, "hook ran off-thread");
        out_of_memory(1);
        assert_eq!(HOOK_CALLS.load(Ordering::SeqCst), 1);
    }
}
