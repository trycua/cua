// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use std::sync::{Mutex, MutexGuard, PoisonError};

pub(crate) const USER: i32 = -71;
pub(crate) const TARGET: i32 = -72;
const OTHER: i32 = -73;

/// A window server that moves only when a test or the guard moves it.
pub(crate) struct Desk {
    pub(crate) front: Option<i32>,
    pub(crate) key: Option<i32>,
    pub(crate) stack: WindowStack,
    pub(crate) user_switched: bool,
    /// Whether fronting an exact window works.
    pub(crate) obeys: bool,
    menu: bool,
    thefts: Vec<i32>,
    next_theft: i32,
    pub(crate) calls: Vec<String>,
}

impl Desk {
    /// Put the windows of `pid` in front of all others.
    pub(crate) fn lift(&mut self, pid: i32) {
        self.stack.0.sort_by_key(|w| w.pid != pid);
    }
}

pub(crate) struct Fake {
    desk: Mutex<Desk>,
    machine: &'static BackgroundMachine,
}

impl Fake {
    pub(crate) fn desk(&self) -> MutexGuard<'_, Desk> {
        self.desk.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn called(&self, call: &str) -> usize {
        self.desk().calls.iter().filter(|c| *c == call).count()
    }

    fn call(&self, call: String) {
        self.desk().calls.push(call);
    }
}

pub(crate) fn win(pid: i32, ordinary: bool, id: u32) -> StackedWindow {
    StackedWindow { pid, id, ordinary }
}

/// Front to back.
pub(crate) fn stack(windows: &[StackedWindow]) -> WindowStack {
    WindowStack(windows.to_vec())
}

/// The user's window over the target's, on a desktop of its own.
pub(crate) fn desk() -> (&'static Fake, KeyFocus) {
    let fake: &'static Fake = Box::leak(Box::new(Fake {
        machine: Box::leak(Box::default()),
        desk: Mutex::new(Desk {
            front: Some(USER),
            key: Some(USER),
            stack: stack(&[win(USER, true, 5), win(TARGET, true, 3)]),
            user_switched: false,
            obeys: true,
            menu: false,
            thefts: Vec::new(),
            next_theft: 40,
            calls: Vec::new(),
        }),
    }));
    let guard = KeyFocus {
        native: fake,
        desktop: Some(fake.machine),
    };
    (fake, guard)
}

impl KeyFocusNative for Fake {
    fn available(&self) -> bool {
        true
    }
    fn observe(&self) {}
    fn listen(&self, pid: i32) -> bool {
        self.call(format!("listen {pid}"));
        let mut table = self.machine.key_focus.lock().unwrap();
        table.listeners.insert(pid, pid.unsigned_abs() as usize);
        true
    }
    fn frontmost(&self) -> Option<i32> {
        self.desk().front
    }
    fn front_process(&self) -> Option<i32> {
        self.desk().front
    }
    fn key_holder(&self) -> Option<i32> {
        self.desk().key
    }
    fn key_window(&self, pid: i32) -> Option<u32> {
        let desk = self.desk();
        desk.stack.0.iter().find(|w| w.pid == pid).map(|w| w.id)
    }
    fn stack(&self) -> WindowStack {
        self.desk().stack.clone()
    }
    fn menu_shown(&self, _: i32) -> bool {
        self.desk().menu
    }
    fn user_switched(&self) -> bool {
        self.desk().user_switched
    }
    fn return_key(&self, pid: i32, _: u32) -> bool {
        self.call(format!("return_key {pid}"));
        let mut desk = self.desk();
        if desk.obeys {
            (desk.front, desk.key) = (Some(pid), Some(pid));
        }
        desk.obeys
    }
    fn activate(&self, pid: i32, all_windows: bool) -> bool {
        self.call(format!("activate {pid} {all_windows}"));
        true
    }
    fn raise(&self, pid: i32) -> bool {
        self.call(format!("raise {pid}"));
        let mut desk = self.desk();
        if !desk.obeys {
            return false;
        }
        desk.lift(pid);
        true
    }
    fn steal(&self) -> Option<i32> {
        self.call("steal".into());
        let mut desk = self.desk();
        desk.next_theft += 1;
        let id = desk.next_theft;
        desk.thefts.push(id);
        Some(id)
    }
    fn release(&self, theft: i32) -> bool {
        self.call(format!("release {theft}"));
        let mut desk = self.desk();
        let live = desk.thefts.contains(&theft);
        desk.thefts.retain(|id| *id != theft);
        live
    }
}

fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn only_a_guarded_target_or_the_driver_counts_as_a_thief() {
    const OWN: i32 = 100;
    let guarded = |pid| pid == 42;
    assert_eq!(classify(42, OWN, guarded), Notice::Release(42));
    assert_eq!(classify(i64::from(OWN), OWN, guarded), Notice::DropOwn);
    // An app the driver is not acting on keeps normal behaviour.
    assert_eq!(classify(7, OWN, guarded), Notice::Pass);
    // A malformed pid passes.
    assert_eq!(classify(i64::MAX, OWN, |_| true), Notice::Pass);
}

#[test]
fn the_targets_theft_is_the_newest_live_one_below_the_drivers() {
    // The target stole id 41 and the driver's lookup took 42.
    let mut tried = Vec::new();
    let released = release_newest_below(42, |id| {
        tried.push(id);
        id == 41
    });
    assert_eq!(released, Some(41));
    assert_eq!(tried, vec![41]);

    // Another app stole in between and already let go: skip its id.
    assert_eq!(release_newest_below(42, |id| id == 40), Some(40));

    // Nothing live within reach: nothing is released, and the search never
    // goes further back than the slack allows.
    let mut tried = Vec::new();
    let released = release_newest_below(42, |id| {
        tried.push(id);
        false
    });
    assert_eq!(released, None);
    assert_eq!(tried, vec![41, 40, 39, 38]);

    // Id 0 means "no theft" and is never released.
    let mut tried = Vec::new();
    release_newest_below(2, |id| {
        tried.push(id);
        false
    });
    assert!(!tried.contains(&0));
}

#[test]
fn a_target_window_above_the_users_window_is_detected() {
    let raised = stack(&[win(42, true, 5), win(7, true, 4), win(7, true, 3)]);
    assert!(raised.raised(42, 7));
    let below = stack(&[win(7, true, 5), win(42, true, 3)]);
    assert!(!below.raised(42, 7));
    // A menu-level window does not count; only ordinary windows are raised.
    let menu_only = stack(&[win(42, false, 9), win(7, true, 4), win(42, true, 2)]);
    assert!(!menu_only.raised(42, 7));
    // Without a window of either app there is nothing to restore.
    assert!(!stack(&[win(42, true, 9)]).raised(42, 7));
}

#[test]
fn a_menu_would_raise_a_window_that_another_app_covers() {
    // The target's window 3 sits under the user's window 5.
    let under = stack(&[win(7, true, 5), win(42, true, 3)]);
    assert!(under.covered(42, 3));
    // Already in front of every other app's window: nothing moves.
    let on_top = stack(&[win(42, true, 5), win(7, true, 3)]);
    assert!(!on_top.covered(42, 5));
    // The target's own windows, menus and the menu bar do not count.
    let own_and_menus = stack(&[
        win(7, false, 7),
        win(7, false, 6),
        win(42, true, 4),
        win(42, true, 3),
    ]);
    assert!(!own_and_menus.covered(42, 3));
    // A window that is not on screen is not judged here.
    assert!(!under.covered(42, 99));

    let (fake, guard) = desk();
    assert!(guard.menu_would_raise(TARGET, 3, || fake.stack()));
    fake.desk().front = Some(TARGET);
    let unread = || panic!("the app in front needs no window order");
    assert!(!guard.menu_would_raise(TARGET, 3, unread));
}

#[test]
fn only_the_targets_own_activation_is_reverted() {
    let (fake, guard) = desk();
    let revert = |target, front| guard.revert(target, front, &UndoWatch::arm());
    // The user's app is still in front, or a third app took it (not ours to
    // undo), or nothing is known.
    for front in [Some(USER), Some(OTHER), None] {
        fake.desk().front = front;
        assert!(!revert(TARGET, USER));
    }
    fake.desk().front = Some(TARGET);
    // A target that is the user's app is never reverted.
    assert!(!revert(TARGET, TARGET));
    fake.desk().user_switched = true;
    assert!(!revert(TARGET, USER), "the user's own switch");
    fake.desk().user_switched = false;
    assert!(fake.desk().calls.is_empty());

    let before = guard.undone();
    assert!(revert(TARGET, USER));
    assert_eq!(fake.desk().front, Some(USER));
    assert_eq!(fake.desk().calls, [format!("return_key {USER}")]);
    assert_eq!(guard.undone().activations, before.activations + 1);

    // Fronting the exact window failed: ask for the app.
    (fake.desk().front, fake.desk().obeys) = (Some(TARGET), false);
    assert!(revert(TARGET, USER));
    assert_eq!(fake.called(&format!("activate {USER} false")), 1);
}

#[test]
fn a_raise_is_put_back_only_while_the_users_app_is_in_front() {
    let (fake, guard) = desk();
    assert!(!guard.restore_raise(TARGET, USER), "nothing was raised");
    fake.desk().lift(TARGET);
    fake.desk().front = Some(OTHER);
    assert!(
        !guard.restore_raise(TARGET, USER),
        "a third app is in front"
    );
    assert!(fake.desk().calls.is_empty());

    fake.desk().front = Some(USER);
    let before = guard.undone();
    assert!(guard.restore_raise(TARGET, USER));
    assert!(!guard.raised(TARGET, USER));
    assert_eq!(guard.undone().raises, before.raises + 1);

    // The app cannot raise its own window: activate it with all of them.
    fake.desk().lift(TARGET);
    fake.desk().obeys = false;
    assert!(guard.restore_raise(TARGET, USER));
    assert_eq!(fake.called(&format!("activate {USER} true")), 1);
}

/// Arming the guard runs before every background action, while the user may
/// be typing. It must not steal key focus: a key event that reached the
/// window server in that instant would go to the driver and be lost.
#[test]
fn arming_the_guard_listens_but_never_moves_key_focus() {
    let (fake, guard) = desk();
    let watch = guard.protect(TARGET, None).expect("guarded");
    let listening = [format!("listen {USER}"), format!("listen {TARGET}")];
    assert_eq!(fake.desk().calls, listening);
    drop(guard.protect(TARGET, None).expect("again"));
    assert_eq!(fake.desk().calls, listening, "one listener per app");
    drop(watch);
    assert!(guard.protect(USER, None).is_none(), "the app in front");
    fake.desk().key = Some(OTHER);
    assert!(
        guard.protect(TARGET, None).is_none(),
        "a panel holds key focus"
    );
}

#[test]
fn a_targets_theft_is_swallowed_and_released_once_its_menu_shows() {
    let (fake, guard) = desk();
    let own = i64::from(std::process::id() as i32);
    let watch = guard.protect(TARGET, None).expect("guarded");
    // The target opened a menu, which also lifted its window.
    let theft = fake.steal().expect("a theft");
    {
        let mut desk = fake.desk();
        desk.calls.clear();
        desk.lift(TARGET);
        desk.menu = true;
    }
    assert!(!guard.lost(USER, own), "no lookup is running");
    assert!(!guard.lost(USER, i64::from(OTHER)), "another app's theft");
    assert!(!guard.lost(TARGET, i64::from(TARGET)), "not the user's app");
    assert!(guard.lost(USER, i64::from(TARGET)));
    eventually("the theft is released", || {
        fake.called(&format!("release {theft}")) == 1
    });
    assert!(fake.desk().thefts.is_empty());
    assert!(!guard.raised(TARGET, USER));
    // The driver's own lookup must not close the target's menu.
    assert!(guard.lost(TARGET, own));
    drop(watch);
}

/// A listener lives as long as a guarded target needs it, and a newer one on
/// the same process retires the older one.
#[test]
fn a_listener_ends_with_the_last_guarded_target() {
    let (_, guard) = desk();
    let watch = guard
        .desktop()
        .guard_order(TARGET, USER, UndoWatch::arm(), guard, None);
    guard.table().front = Some(USER);
    for (pid, listener) in [(USER, 1), (TARGET, 2), (OTHER, 3)] {
        guard.add_listener(pid, listener);
    }
    assert!(
        guard.keep_listener(USER, 1) && guard.keep_listener(TARGET, 2),
        "a live lease"
    );
    assert!(!guard.keep_listener(TARGET, 4), "not the registered one");
    drop(watch);
    assert!(guard.keep_listener(TARGET, 2), "the tail after the lease");
    assert!(!guard.keep_listener(OTHER, 3), "nothing acts on it");
    assert_eq!(guard.listener(OTHER), None);
    guard.remove_listener(2);
    assert_eq!(guard.listener(TARGET), None);
}

#[test]
fn an_activation_is_undone_only_for_its_app() {
    let (fake, guard) = desk();
    let lease = guard.guard(TARGET, Some(USER), "test.activated", None);
    let before = guard.undone();
    guard.activated(TARGET);
    assert_eq!(fake.called(&format!("activate {USER} false")), 1);
    assert_eq!(guard.undone().activations, before.activations + 1);
    guard.activated(OTHER);
    assert_eq!(fake.called(&format!("activate {USER} false")), 1);
    drop(lease);
    guard.activated(TARGET);
    assert_eq!(fake.called(&format!("activate {USER} false")), 1, "over");
}

#[tokio::test]
async fn an_action_is_protected_until_shortly_after_it_ends() {
    let (fake, guard) = desk();
    let undone = || fake.called(&format!("activate {USER} false"));
    let action = || async { guard.activated(TARGET) };
    guard
        .suppressed(Some(TARGET), Some(USER), "test.suppressed", action)
        .await;
    assert_eq!(undone(), 1);
    guard.activated(TARGET);
    assert_eq!(undone(), 2, "a late answer to the action");
    // Neither the user's own app nor a foreground host is guarded.
    guard
        .suppressed(Some(USER), Some(USER), "test.own", || async {
            guard.activated(USER)
        })
        .await;
    tokio::time::sleep(ACTIVATION_TAIL * 2).await;
    DesktopMode::Foreground
        .scope(guard.suppressed(Some(TARGET), Some(USER), "test.direct", action))
        .await;
    assert_eq!(undone(), 2);
}
