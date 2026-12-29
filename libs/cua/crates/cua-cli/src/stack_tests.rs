//! The stack and future sizes of the command functions. In an unoptimized
//! build every `.await` has its own stack slots, so a dispatcher that awaits
//! its subcommands without [`crate::util::boxed`] takes the sum of all of
//! them (once 1.6 to 2.4 MiB per function) whichever one runs.

use super::tests::on_cli_stack;
use super::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// Most stack a command may use, SDK calls included. Windows gives a main
/// thread 1 MiB.
const MAX_STACK: usize = 1024 * 1024;
/// Most bytes a command's future may be.
pub(crate) const MAX_FUTURE: usize = 16 * 1024;

thread_local! {
    /// Where this thread's stack was when the measured command was last
    /// polled; 0 when none is being polled.
    static POLLED_AT: Cell<usize> = const { Cell::new(0) };
    /// The most stack in use below that point at an allocation.
    static DEEPEST: Cell<usize> = const { Cell::new(0) };
}

#[inline(never)]
fn stack_address() -> usize {
    let here = 0u8;
    std::hint::black_box(&raw const here) as usize
}

/// The system allocator, noting the stack in use at each allocation: every
/// command allocates, even one that ends in an error before it prints.
struct Probe;

#[global_allocator]
static PROBE: Probe = Probe;

// SAFETY: every call goes to `System` unchanged.
unsafe impl GlobalAlloc for Probe {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let polled_at = POLLED_AT.get();
        if polled_at != 0 {
            let used = polled_at.abs_diff(stack_address());
            DEEPEST.set(DEEPEST.get().max(used));
        }
        // SAFETY: the caller's contract is `System`'s.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// Runs `cua --embedded <args>` and returns the most stack it used.
async fn stack_of(args: &[&str]) -> usize {
    let argv = ["cua", "--embedded"].iter().chain(args).copied();
    let cli = Cli::try_parse_from(argv).unwrap();
    let mut out = Vec::new();
    let mut command = Box::pin(run(cli, &mut out));
    DEEPEST.set(0);
    // Its result does not matter: a command whose feature ships with Cua
    // Spaces is refused by the SDK, from the same frames.
    let _ = std::future::poll_fn(|cx| {
        POLLED_AT.set(stack_address());
        let poll = command.as_mut().poll(cx);
        POLLED_AT.set(0);
        poll
    })
    .await;
    DEEPEST.get()
}

/// The size of the future a command function returns.
pub(crate) fn future_size<C, F>(
    _: impl FnOnce(&'static Arc<Cua>, C, bool, &'static mut dyn Write) -> F,
) -> usize {
    size_of::<F>()
}

#[test]
fn a_command_uses_little_stack_whatever_its_siblings_await() {
    on_cli_stack(|| async {
        let _env = util::test_env::isolated();
        let mut over = vec![];
        for args in [
            &["agent", "harnesses"][..],
            &["agent", "schedule", "ls"],
            &["agent", "ls", "dev"],
            &["volume", "status"],
            &["connections", "list"],
            &["hotspot", "status", "dev"],
            &["spaces", "orphans"],
        ] {
            let used = stack_of(args).await;
            println!("{args:?}: {used} bytes of stack");
            if used > MAX_STACK {
                over.push(format!("{args:?} uses {used} bytes of stack"));
            }
        }
        assert!(over.is_empty(), "{over:#?}");
    });
}

#[test]
fn command_futures_are_small() {
    let run_size = {
        fn of<F>(_: impl FnOnce(Cli, &'static mut dyn Write) -> F) -> usize {
            size_of::<F>()
        }
        [("run", of(run)), ("run_sdk", of(run_sdk))]
    };
    let mut over = vec![];
    for (name, size) in run_size.into_iter().chain([
        ("agent_cmd::run", future_size(agent_cmd::run)),
        ("persistent_cmd::run", future_size(persistent_cmd::run)),
        ("drive_cmd::run", future_size(drive_cmd::run)),
        ("connections_cmd::run", future_size(connections_cmd::run)),
        (
            "network_cmd::run_hotspot",
            future_size(network_cmd::run_hotspot),
        ),
        ("host::run_spaces_sdk", future_size(host::run_spaces_sdk)),
    ]) {
        println!("{name}: {size} bytes");
        if size > MAX_FUTURE {
            over.push(format!("{name} is {size} bytes"));
        }
    }
    assert!(over.is_empty(), "{over:#?}");
}
