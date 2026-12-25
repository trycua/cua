// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one native subscription behind the desktop journal, and what it has
//! already reported. Toolkits repeat themselves: a text reflow resends a move,
//! an old window is announced as created, a suggestion list starts a menu that
//! never opens. Adapters translate their notices. Only a fact that changed
//! reaches the journal.

use super::{BackgroundMachine, Event};
use std::collections::{HashMap, VecDeque};
use std::sync::{mpsc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Rounded `(x, y, width, height)` of a window the user can see.
pub type Bounds = (i32, i32, i32, i32);
type Stop = Box<dyn FnOnce() + Send>;

/// A client can start menus that it never ends.
const MAX_MUTED_MENUS: usize = 64;

#[derive(Default)]
struct Seen {
    open: bool,
    /// Opened without taking focus. Its close is not news either.
    passive: bool,
    bounds: Option<Bounds>,
}

#[derive(Default)]
pub(super) struct Filter {
    windows: HashMap<u64, Seen>,
    muted: VecDeque<(u64, i32)>,
}

impl Filter {
    fn seed(&mut self, windows: impl IntoIterator<Item = (u64, Option<Bounds>)>) {
        *self = Self::default();
        for (id, bounds) in windows {
            self.adopt(id, bounds);
        }
    }

    fn adopt(&mut self, id: u64, bounds: Option<Bounds>) {
        if id != 0 {
            let seen = self.windows.entry(id).or_default();
            seen.open = true;
            seen.passive = false;
            seen.bounds = seen.bounds.or(bounds);
        }
    }

    fn admits(&mut self, event: Event, bounds: Option<Bounds>) -> bool {
        match event {
            // Hidden, cloaked and 1 px windows are toolkit helpers.
            Event::Open(w) => {
                let Some(bounds) = bounds.filter(|b| w.id != 0 && b.2 >= 2 && b.3 >= 2) else {
                    return false;
                };
                let seen = self.windows.entry(w.id).or_default();
                seen.passive = false;
                if std::mem::replace(&mut seen.open, true) {
                    return false;
                }
                seen.bounds = Some(bounds);
                true
            }
            Event::Configure(w) => bounds.is_none_or(|now| {
                let seen = self.windows.entry(w.id).or_default();
                seen.bounds.replace(now) != Some(now)
            }),
            Event::Close(w) => !self.forget(w.id).is_some_and(|seen| seen.passive),
            Event::Focus(w) | Event::Modal(w) | Event::Menu(w, _) => {
                if let Some(seen) = self.windows.get_mut(&w.id) {
                    seen.passive = false;
                }
                true
            }
            _ => true,
        }
    }

    fn forget(&mut self, id: u64) -> Option<Seen> {
        self.muted.retain(|&(window, _)| window != id);
        self.windows.remove(&id)
    }

    fn mute_menu(&mut self, id: u64, child: i32) {
        if self.muted.len() == MAX_MUTED_MENUS {
            self.muted.pop_front();
        }
        self.muted.push_back((id, child));
    }

    fn unmute_menu(&mut self, id: u64, child: i32) -> bool {
        let muted = self.muted.iter().rposition(|&menu| menu == (id, child));
        muted.and_then(|at| self.muted.remove(at)).is_some()
    }
}

pub(super) struct Source {
    scope: u32,
    stop: Stop,
    thread: JoinHandle<()>,
}

/// A source thread's report that it has subscribed.
pub struct Ready(mpsc::SyncSender<(bool, Stop)>);

impl Ready {
    /// Report whether every required notice is covered, and how to end the
    /// source. `false` means nobody waits for it any more, so it must return.
    pub fn up(self, connected: bool, stop: impl FnOnce() + Send + 'static) -> bool {
        self.0.send((connected, Box::new(stop))).is_ok()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl BackgroundMachine {
    /// Keep one native source running for `scope`, on a thread of its own,
    /// and report whether the desktop is subscribed. A source for another
    /// scope is stopped first. `run` returns when its subscription ends.
    pub fn feed(
        &'static self,
        name: &str,
        scope: u32,
        wait: Duration,
        run: impl FnOnce(Ready) + Send + 'static,
    ) -> bool {
        let mut slot = lock(&self.source);
        let live = |s: &Source| s.scope == scope && !s.thread.is_finished();
        if slot.as_ref().is_some_and(live) {
            return self.snapshot().connected;
        }
        if let Some(previous) = slot.take() {
            (previous.stop)();
        }
        let (ready, started) = mpsc::sync_channel(0);
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            run(Ready(ready));
            let mut slot = lock(&self.source);
            let current = thread::current().id();
            if slot
                .take_if(|s| s.thread.thread().id() == current)
                .is_some()
            {
                self.set_connected(false);
            }
        });
        let started = started.recv_timeout(wait);
        let connected = matches!(started, Ok((true, _)));
        *slot = thread
            .ok()
            .zip(started.ok())
            .map(|(thread, (_, stop))| Source {
                scope,
                stop,
                thread,
            });
        self.set_connected(connected);
        if !connected {
            tracing::warn!(name, "could not subscribe to desktop events");
        }
        connected
    }

    fn set_connected(&self, connected: bool) {
        if self.snapshot().connected != connected {
            self.publish(if connected {
                Event::Connected
            } else {
                Event::Disconnected
            });
        }
    }

    /// Replace what the subscription knows with the windows open right now.
    pub fn seed(&self, windows: impl IntoIterator<Item = (u64, Option<Bounds>)>) {
        lock(&self.filter).seed(windows);
    }

    /// A window the caller already works with opens no more.
    pub fn adopt(&self, id: u64, bounds: Option<Bounds>) {
        lock(&self.filter).adopt(id, bounds);
    }

    pub fn is_open(&self, id: u64) -> bool {
        lock(&self.filter).windows.get(&id).is_some_and(|w| w.open)
    }

    /// Publish a native notice unless it repeats what is known. An open needs
    /// the window's visible bounds. A move without them is always news.
    pub fn notice(&self, event: Event, bounds: Option<Bounds>) {
        if lock(&self.filter).admits(event, bounds) {
            self.publish(event);
        }
    }

    /// A popup that leaves focus alone opens and closes without a word,
    /// unless it takes focus or a menu later.
    pub fn ignore_popup(&self, id: u64) {
        let mut filter = lock(&self.filter);
        let seen = filter.windows.entry(id).or_default();
        seen.passive = id != 0 && !seen.open;
    }

    /// A hidden window may open again under the same id.
    pub fn forget(&self, id: u64) {
        lock(&self.filter).forget(id);
    }

    /// Drop a menu start that opened no menu, together with its end.
    pub fn mute_menu(&self, id: u64, child: i32) {
        lock(&self.filter).mute_menu(id, child);
    }

    /// Whether this menu end belongs to a muted start.
    pub fn unmute_menu(&self, id: u64, child: i32) -> bool {
        lock(&self.filter).unmute_menu(id, child)
    }
}

#[cfg(test)]
mod tests {
    use super::super::Window;
    use super::*;

    const RECT: Option<Bounds> = Some((84, 31, 940, 680));

    fn window(id: u64) -> Window {
        Window { pid: 1, id }
    }

    #[test]
    fn only_new_visible_windows_and_real_moves_are_news() {
        let mut filter = Filter::default();
        filter.seed([(100, RECT), (0, RECT)]);
        let moved = Some((120, 31, 940, 680));
        for (event, bounds, news) in [
            // A text reflow resends the geometry of a window that stayed put.
            (Event::Configure(window(100)), RECT, false),
            (Event::Configure(window(100)), moved, true),
            (Event::Configure(window(100)), moved, false),
            (Event::Configure(window(100)), None, true),
            // An open window announced late, then helpers nobody can see.
            (Event::Open(window(100)), moved, false),
            (Event::Open(window(0)), RECT, false),
            (Event::Open(window(201)), None, false),
            (Event::Open(window(202)), Some((0, 0, 1, 1)), false),
            // Created and then shown. After it closes, the id is new again.
            (Event::Open(window(203)), RECT, true),
            (Event::Open(window(203)), RECT, false),
            (Event::Close(window(203)), None, true),
            (Event::Open(window(203)), RECT, true),
            (Event::Close(window(0)), None, true),
        ] {
            assert_eq!(filter.admits(event, bounds), news, "{event:?} {bounds:?}");
        }
        filter.forget(203);
        assert!(filter.admits(Event::Open(window(203)), RECT));
    }

    #[test]
    fn a_passive_popup_closes_quietly_unless_it_became_active() {
        let machine = BackgroundMachine::default();
        let news = |event| lock(&machine.filter).admits(event, RECT);
        machine.ignore_popup(501);
        assert!(!news(Event::Close(window(501))));
        assert!(news(Event::Close(window(501))), "dropped once");
        // An open window never turns passive, and a refused open changes nothing.
        assert!(news(Event::Open(window(502))));
        machine.ignore_popup(502);
        assert!(news(Event::Close(window(502))));
        machine.ignore_popup(503);
        assert!(!lock(&machine.filter).admits(Event::Open(window(503)), None));
        assert!(news(Event::Configure(window(503))));
        assert!(!news(Event::Close(window(503))));
        for activity in [
            Event::Open(window(504)),
            Event::Focus(window(504)),
            Event::Modal(window(504)),
            Event::Menu(window(504), true),
            Event::Menu(window(504), false),
        ] {
            machine.ignore_popup(504);
            assert!(!machine.is_open(504));
            assert!(news(activity));
            assert!(news(Event::Close(window(504))), "{activity:?}");
        }
        machine.ignore_popup(505);
        machine.seed([]);
        assert!(news(Event::Close(window(505))));
    }

    #[test]
    fn muted_menus_pair_their_ends_and_stay_bounded() {
        let mut filter = Filter::default();
        filter.mute_menu(100, -9);
        filter.mute_menu(100, -9);
        assert!(filter.unmute_menu(100, -9) && filter.unmute_menu(100, -9));
        assert!(!filter.unmute_menu(100, -9));
        filter.mute_menu(100, -11);
        filter.mute_menu(200, -11);
        filter.forget(100);
        assert!(!filter.unmute_menu(100, -11) && filter.unmute_menu(200, -11));
        for child in 0..=MAX_MUTED_MENUS as i32 {
            filter.mute_menu(300, child);
        }
        assert!(!filter.unmute_menu(300, 0));
        assert!(filter.unmute_menu(300, MAX_MUTED_MENUS as i32));
    }

    #[test]
    fn one_source_runs_per_scope_and_its_end_disconnects() {
        let machine: &'static BackgroundMachine = Box::leak(Box::default());
        let wait = Duration::from_secs(5);
        let source = |ready: Ready| {
            let (stop, stopped) = mpsc::channel::<()>();
            if ready.up(true, move || drop(stop)) {
                let _ = stopped.recv();
            }
        };
        assert!(machine.feed("one", 1, wait, source));
        assert!(machine.feed("same", 1, wait, |_| panic!("already running")));
        let first = machine.snapshot();
        // Moving to another process stops the first source. Its end is not
        // the desktop's.
        assert!(machine.feed("two", 2, wait, source));
        assert_eq!(machine.snapshot().epoch, first.epoch);
        // A source that cannot subscribe leaves the desktop unsubscribed, and
        // the next watch tries again.
        assert!(!machine.feed("broken", 3, wait, |_| {}));
        assert!(!machine.snapshot().connected);
        assert!(machine.feed("again", 3, wait, |ready| {
            ready.up(true, || {});
        }));
        let ended = || {
            machine.until(std::time::Instant::now() + wait, |s| {
                (!s.connected).then_some(())
            })
        };
        assert!(ended().is_some(), "its thread returned");
    }
}
