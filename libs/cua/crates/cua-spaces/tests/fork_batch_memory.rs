//! What a batch request costs before it is refused, in a process of its own:
//! the allocator counts for all of it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use cua_proto::daemon::v1::ForkSandboxBatchRequest;
use cua_spaces::fork_batch::BatchSpec;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

struct Counting;

// SAFETY: every call goes to the system allocator as it came.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCATED.fetch_add(l.size(), Ordering::Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// A count far over the limit is refused before its groups are made. (The
/// largest one would take hundreds of gigabytes; it is asked for only once a
/// smaller one was cheap.)
#[test]
fn a_count_over_the_limit_costs_nothing() {
    for count in [200_000, u32::MAX] {
        let request = ForkSandboxBatchRequest {
            source: "w".into(),
            count,
            group_size: 1,
            ..Default::default()
        };
        let before = ALLOCATED.load(Ordering::Relaxed);
        assert!(BatchSpec::from_request(request).is_err());
        let used = ALLOCATED.load(Ordering::Relaxed) - before;
        assert!(used < 1 << 20, "{count} forks: {used} bytes allocated");
    }
}
