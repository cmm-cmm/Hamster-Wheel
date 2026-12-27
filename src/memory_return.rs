//! Gives memory back to the system after a burst.
//!
//! glibc keeps what the program freed for the next allocation. It returns
//! only the free end of a heap, so one small block that lives on, a
//! connection's say, can hold hundreds of megabytes below it: after a burst of
//! large responses or slow clients the server would stay at its highest use
//! until it restarts, and a container would be sized, or killed, by it.
//!
//! A thread looks now and then. When much of what is resident has been free
//! for a while, `malloc_trim` returns the free pages. A fixed allocation
//! threshold (`MALLOC_MMAP_THRESHOLD_`) would do the same all the time, at the
//! price of fresh, zeroed pages for every large file read.
//!
//! Other systems need none of this: the Windows heap returns memory itself.

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod glibc {
    use std::{ffi::c_int, fs, thread, time::Duration};

    /// Between two looks.
    const LOOK: Duration = Duration::from_secs(15);

    /// Free but resident memory worth returning.
    pub(super) const WORTH: usize = 64 * 1_024 * 1_024;

    /// After returning memory, how many looks to skip. A server whose load
    /// comes in waves would otherwise return pages it is about to need.
    pub(super) const REST: u32 = 8;

    /// `struct mallinfo2`, in glibc since 2.33.
    #[repr(C)]
    struct Mallinfo {
        arena: usize,
        ordblks: usize,
        smblks: usize,
        hblks: usize,
        hblkhd: usize,
        usmblks: usize,
        fsmblks: usize,
        uordblks: usize,
        fordblks: usize,
        keepcost: usize,
    }

    unsafe extern "C" {
        fn mallinfo2() -> Mallinfo;
        fn malloc_trim(pad: usize) -> c_int;
    }

    /// Bytes in use by the program, in every arena.
    pub(super) fn in_use() -> usize {
        // SAFETY: takes no argument and locks each arena while it reads it.
        let info = unsafe { mallinfo2() };
        info.uordblks.saturating_add(info.hblkhd)
    }

    pub(super) fn trim() {
        // SAFETY: touches only free memory, and locks each arena meanwhile.
        unsafe { malloc_trim(0) };
    }

    /// Resident memory that is not backed by a file.
    ///
    /// Every Linux target glibc Hamster is built for has 4 KiB pages; with
    /// larger ones this reads low, and memory is returned later than it could.
    pub(super) fn resident() -> Option<usize> {
        let statm = fs::read_to_string("/proc/self/statm").ok()?;
        let mut pages = statm.split(' ').skip(1).map(str::parse::<usize>);
        let resident = pages.next()?.ok()?;
        let shared = pages.next()?.ok()?;
        Some(resident.saturating_sub(shared).saturating_mul(4_096))
    }

    /// Whether to return memory now, asked once per look.
    #[derive(Debug, Default)]
    pub(super) struct Judge {
        free_before: bool,
        rest: u32,
    }

    impl Judge {
        /// `free` is what is resident without being in use. It has to be there
        /// on two looks in a row: a busy server frees and takes all the time.
        pub(super) const fn returns(&mut self, free: usize) -> bool {
            if self.rest > 0 {
                self.rest -= 1;
                return false;
            }
            if free < WORTH {
                self.free_before = false;
                return false;
            }
            if !self.free_before {
                self.free_before = true;
                return false;
            }
            self.free_before = false;
            self.rest = REST;
            true
        }
    }

    pub(super) fn watch() {
        // Without the thread the server only keeps more memory than it needs.
        let _ = thread::Builder::new()
            .name("memory-return".to_owned())
            .stack_size(64 * 1_024)
            .spawn(|| {
                let mut judge = Judge::default();
                loop {
                    thread::sleep(LOOK);
                    let Some(resident) = resident() else { return };
                    // Reading the heap's books takes its locks, so a small
                    // process is left alone.
                    let free = if resident < WORTH {
                        0
                    } else {
                        resident.saturating_sub(in_use())
                    };
                    if judge.returns(free) {
                        trim();
                    }
                }
            });
    }
}

/// Starts watching, where the system's allocator needs it.
pub(crate) fn watch() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    glibc::watch();
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    use super::glibc::{Judge, REST, WORTH, in_use, resident, trim};

    #[test]
    fn memory_goes_back_when_it_stayed_free_and_then_not_for_a_while() {
        let mut judge = Judge::default();
        assert!(!judge.returns(WORTH), "one look proves nothing");
        assert!(!judge.returns(WORTH - 1), "it was used again");
        assert!(!judge.returns(WORTH));
        assert!(judge.returns(WORTH));
        for _ in 0..REST {
            assert!(!judge.returns(usize::MAX));
        }
        assert!(!judge.returns(WORTH));
        assert!(judge.returns(WORTH));
    }

    #[test]
    fn free_memory_below_a_live_block_is_returned() {
        // Too small for blocks of their own, so they all share a heap.
        const BLOCK: usize = 16 * 1_024;
        let blocks: Vec<Vec<u8>> = (0..4 * WORTH / BLOCK).map(|_| vec![1; BLOCK]).collect();
        let held = in_use();
        let last = blocks.into_iter().next_back();
        let freed = held.saturating_sub(in_use());
        assert!(freed > 3 * WORTH, "{freed} bytes were freed");
        trim();
        let kept = resident().expect("statm").saturating_sub(in_use());
        assert!(kept < 2 * WORTH, "{kept} free bytes are still resident");
        drop(last);
    }
}
