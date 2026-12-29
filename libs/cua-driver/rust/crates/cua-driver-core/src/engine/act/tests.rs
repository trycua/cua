// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The order of the native steps, on the desktop that isn't there.

use super::*;
use crate::os::Os;
use crate::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EvidenceKind},
    command::Call,
    command::DeliveryMode,
    element_token::ResolvedElement,
    engine::observe::window::tests::{Desktop as Screen, Fake},
    os::*,
};
use crate::{
    drag_path::DragPath,
    engine::NativeCommand,
    wire::{Operation, TestOperation},
};
use serde_json::json;
use std::sync::{Arc, Mutex};

type TestOs = Fake<'l'>;
type Log = Arc<Mutex<Vec<String>>>;

/// What the fake desktop does with input.
#[derive(Default)]
pub(crate) struct Acts {
    pub(crate) aimed: Mutex<Vec<(f64, f64)>>,
    log: Log,
    /// Accessibility does it by itself.
    a11y: bool,
    /// A control with no spatial bounds can still accept an AT-SPI action.
    pub(crate) semantic_click: Option<ActualDelivery>,
    /// Even a foreground call reaches the target from behind.
    behind: bool,
    pub(crate) refuse_release_once: std::sync::atomic::AtomicBool,
    pub(crate) uncertain_press: bool,
    /// The input itself fails.
    fails: bool,
    /// `acquire_foreground` returns this refusal detail.
    front_refused: Option<&'static str>,
    /// Direct foreground writes ask core to focus the control afterwards.
    focus_written: bool,
    /// `control_focus` returns this refusal detail.
    focus_refused: Option<&'static str>,
    /// The second write of a value that the app replaced is refused.
    rewrite_refused: Option<&'static str>,
    /// `Foreground::after` verifies it runs on the blocking `in_turn` thread
    /// where `block_on` is legal, never on the caller's tokio worker thread.
    after_blocks_on_runtime: bool,
    field: Mutex<TextField>,
}

/// A text field that shows what it is typed.
#[derive(Default)]
struct TextField {
    text: String,
    selected: bool,
    /// How many of the characters it takes.
    takes: usize,
    /// It does not say what it holds.
    silent: bool,
    /// Its value can be written after all.
    written: bool,
    /// It accepts a written value and keeps its own.
    stubborn: bool,
    /// Direct writes return `Written::Done` instead of `Written::Accepted`.
    done: bool,
    /// Preset `committed` verdict on a direct write.
    committed: Option<cua_driver_contract::ActionCommit>,
    /// Texts the app puts back immediately during each write once focused.
    reloads_on_write: Vec<&'static str>,
    /// Texts the app puts back, each over one value, once the field has the focus.
    reloads: Vec<&'static str>,
    /// Reads that still show the value before the app puts its text back.
    reload_after: usize,
    /// The field belongs to a reload-prone window that opts into post-focus watching.
    watch_reload: bool,
    /// The control loses focus to a sibling when the app replaces its text.
    blur_on_reload: bool,
    /// The control stops reporting its value after this many reads.
    silent_after: Option<usize>,
    /// The control loses focus to a sibling after this many reads while keeping its text.
    blur_after: Option<usize>,
    /// A write gives the field the focus by itself.
    grabs_focus: bool,
    focused: bool,
    reads: usize,
}

impl TextField {
    fn write(&mut self, text: &str) {
        self.text = text.to_owned();
        self.focused |= self.grabs_focus;
        if self.focused && !self.reloads_on_write.is_empty() {
            self.text = self.reloads_on_write.remove(0).to_owned();
            if self.blur_on_reload {
                self.focused = false;
            }
        }
    }
    fn read(&mut self) -> String {
        self.reads += 1;
        if self.focused && !self.reloads.is_empty() {
            if self.reload_after == 0 {
                self.text = self.reloads.remove(0).to_owned();
                if self.blur_on_reload {
                    self.focused = false;
                }
            } else {
                self.reload_after -= 1;
            }
        }
        self.text.clone()
    }
}

pub(crate) struct Guard {
    log: Log,
    acquired_on: std::thread::ThreadId,
    after_blocks_on_runtime: bool,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.log.lock().unwrap().push("give back".to_owned());
    }
}

impl Guard {
    pub(crate) fn after(&self) -> AfterRelease {
        let log = self.log.clone();
        let acquired_on = self.acquired_on;
        let check = self.after_blocks_on_runtime;
        Box::new(move |sent| {
            if check {
                // Matches Linux post-release AT-SPI queries: calling `block_on`
                // on a separate runtime (or the current handle) panics with
                // "Cannot start a runtime from within a runtime" if `after`
                // escaped `in_turn` onto a tokio worker thread.
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(async {});
                tokio::runtime::Handle::current().block_on(async {});
                assert_eq!(
                    std::thread::current().id(),
                    acquired_on,
                    "Foreground::after must run on the in_turn thread"
                );
            }
            log.lock().unwrap().push("look".to_owned());
            sent.note("A window opened.")
        })
    }
}

impl Acts {
    fn say(&self, step: impl Into<String>) {
        self.log.lock().unwrap().push(step.into());
    }

    pub fn acquire(&self, front: &str) -> Result<Guard, Refusal> {
        self.say(format!("take {front}"));
        if let Some(detail) = self.front_refused {
            return Err(Refusal::new(RefusalCode::ForegroundUnavailable, detail));
        }
        Ok(Guard {
            log: self.log.clone(),
            acquired_on: std::thread::current().id(),
            after_blocks_on_runtime: self.after_blocks_on_runtime,
        })
    }

    pub(crate) fn send(&self, step: impl Into<String>, mode: ActualDelivery) -> Sent {
        self.say(step);
        let sent = DeliveryOutcome::sent(ActionTransport::LinuxXTest, mode);
        (!self.fails)
            .then_some(sent)
            .ok_or_else(|| Refusal::failed("no pointer"))
    }

    fn attempt(&self) -> Result<Attempt, Refusal> {
        if self.a11y {
            return self
                .send("a11y", ActualDelivery::Background)
                .map(Attempt::Done);
        }
        self.say("a11y can't");
        Ok(Attempt::Fallback)
    }
}

use ActualDelivery::{Background as Behind, Foreground as Front};

impl<const OS: char> Fake<OS> {
    pub(crate) async fn send_click(&self, input: Input<Self, Click>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::aim, Self::show).await?;
        if let Attempt::Done(sent) = self.control_press(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::front, Self::bg_pointer, Self::fg_pointer)
            .await
    }
    pub(crate) async fn send_hover(&self, input: Input<Self, Hover>) -> Sent {
        let act = Aimed::prepare(self, input, Self::aim, Self::show).await?;
        self.bg_hover(act).await
    }
    pub(crate) async fn send_drag(&self, input: Input<Self, Drag>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::aim, Self::show).await?;
        if act.input.call.pixels != crate::command::Pixels::Native {
            act.input.action.path = act.input.action.path.map_points(|(x, y)| (x * 2., y * 2.));
        }
        act.deliver(self, Self::front, Self::bg_drag, Self::fg_drag)
            .await
    }
    pub(crate) async fn send_scroll(&self, input: Input<Self, Scroll>) -> Sent {
        let act = Aimed::prepare(self, input, Self::aim, Self::show).await?;
        act.deliver(self, Self::front, Self::bg_scroll, Self::fg_scroll)
            .await
    }
    pub(crate) async fn send_key(&self, input: Input<Self, Key>) -> Sent {
        let act = Aimed::prepare(self, input, Self::aim, Self::show).await?;
        act.focus(self).await?;
        act.deliver(self, Self::front, Self::bg_key, Self::fg_key)
            .await
    }
    pub(crate) async fn send_text(&self, input: Input<Self, Text>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::aim, Self::show).await?;
        act.focus(self).await?;
        if let Attempt::Done(sent) = self.control_insert_text(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::front, Self::bg_text, Self::fg_text)
            .await
    }
    pub(crate) async fn send_value(&self, input: Input<Self, String>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::aim, Self::show).await?;
        let watched = {
            let field = self.0.acts.field.lock().unwrap();
            field.watch_reload && !field.done && !field.focused
        };
        let written = self.control_set_value(&mut act).await?;
        let written = match (written, watched) {
            (Written::Accepted(sent), true) => Written::AcceptedExact(sent),
            (written, _) => written,
        };
        let (act, sent) = act
            .confirm(self, written, Self::control_read_value, Self::watch_value)
            .await?;
        let Some(sent) = sent else {
            return act
                .deliver(self, Self::front, Self::type_behind, |os, guard, act| {
                    os.retype(&Held::Front(guard), act)
                })
                .await;
        };
        let front = self
            .focus_written(&act)
            .then(|| act.front(self, Self::front))
            .flatten();
        let noop = sent.record.effect == ActionEffect::SuspectedNoop;
        let replaced = noop && watched && self.0.acts.field.lock().unwrap().focused;
        let act = Arc::new(act);
        let aimed = act.clone();
        let (read, watch) = (Self::control_read_value, Self::watch_value);
        let mut sent =
            act::focus_after_write(self, front, sent, replaced, move |os, guard, sent| {
                if sent.record.effect == ActionEffect::SuspectedNoop {
                    if !os.0.acts.field.lock().unwrap().focused {
                        return Ok(());
                    }
                } else {
                    os.control_focus(&Held::Front(guard), &aimed)?;
                }
                if watched {
                    aimed.keep(os, sent, read, watch, || {
                        if let Some(detail) = os.0.acts.rewrite_refused {
                            return Err(Refusal::new(RefusalCode::ForegroundUnavailable, detail));
                        }
                        if !os.0.acts.field.lock().unwrap().focused {
                            return Err(Refusal::new(
                                RefusalCode::ForegroundUnavailable,
                                "the control lost the keyboard focus",
                            ));
                        }
                        crate::desktop_state::Dispatch::current().admit()?;
                        os.write_value(&aimed.input.action)
                    });
                    if sent.record.effect != ActionEffect::SuspectedNoop
                        && !os.0.acts.field.lock().unwrap().focused
                    {
                        return Err(Refusal::new(
                            RefusalCode::ForegroundUnavailable,
                            "the control lost the keyboard focus while verifying the value",
                        ));
                    }
                }
                Ok(())
            })
            .await;
        let unwatched = sent.record.committed == Some(ActionCommit::Unproven);
        if watched && unwatched && sent.record.effect == ActionEffect::Confirmed {
            act.lost(self, &mut sent, read, watch, std::time::Duration::ZERO);
        }
        Ok(sent)
    }
    fn retype(&self, held: &Held<'_, Guard, Guard>, act: &Aimed<Self, String>) -> Sent {
        self.control_focus(held, act)?;
        act::Edit {
            read: &|| self.control_read_value(act),
            watch: &|| self.watch_value(act),
            ready: &|| true,
            select: &|| self.select_value(held, act),
            send: &|text| self.send_text_chunk(held, act, text),
            delete: &|| self.delete_selection(held, act),
            commit: &|| self.commit_value(held, act),
        }
        .retype(&act.input.action, self.typed_by(held), held.mode(), || {
            self.without_keys(act)
        })
    }
    pub(crate) async fn send_menu(&self, menu: Menu) -> Sent {
        let attempt = self.control_menu(&menu).await?;
        act::menu(self, menu, attempt, Self::menu_front, Self::fg_menu).await
    }

    async fn aim<T>(&self, input: &Input<Self, T>) -> Result<(), Refusal> {
        if let Some(p) = input.point {
            self.0.acts.aimed.lock().unwrap().push(p)
        }
        self.0.acts.say("aim");
        Ok(())
    }
    async fn show<T>(&self, _: &Aimed<Self, T>) {
        self.0.acts.say("show");
    }
    fn front<T>(&self, _: &Aimed<Self, T>) -> Option<&'static str> {
        (!self.0.acts.behind).then_some("window")
    }

    async fn control_press(&self, _: &mut Aimed<Self, Click>) -> Result<Attempt, Refusal> {
        if let Some(mode) = self.0.acts.semantic_click {
            return Ok(Attempt::Done(DeliveryOutcome::sent(
                ActionTransport::LinuxAtSpiAction,
                mode,
            )));
        }
        self.0.acts.attempt()
    }
    async fn bg_pointer(&self, act: Aimed<Self, Click>) -> Sent {
        if act.input.action.recorded.is_some() {
            self.0.acts.say("recorded click");
        }
        let step = format!("{} behind", act.input.action.action);
        self.0.acts.send(step, Behind)
    }
    fn fg_pointer(&self, _: &Guard, _: &Aimed<Self, Click>) -> Sent {
        self.0.acts.send("press in front", Front)
    }

    async fn bg_hover(&self, _: Aimed<Self, Hover>) -> Sent {
        self.0.acts.send("hover behind", Behind)
    }

    async fn bg_drag(&self, act: Aimed<Self, Drag>) -> Sent {
        let points: Vec<_> = act.input.action.path.points().collect();
        self.0.acts.send(format!("drag behind {points:?}"), Behind)
    }
    fn fg_drag(&self, _: &Guard, act: &Aimed<Self, Drag>) -> Sent {
        let points: Vec<_> = act.input.action.path.points().collect();
        self.0.acts.send(format!("drag in front {points:?}"), Front)
    }

    async fn bg_scroll(&self, _: Aimed<Self, Scroll>) -> Sent {
        self.0.acts.send("scroll behind", Behind)
    }
    fn fg_scroll(&self, _: &Guard, _: &Aimed<Self, Scroll>) -> Sent {
        self.0.acts.send("scroll in front", Front)
    }

    async fn bg_key(&self, _: Aimed<Self, Key>) -> Sent {
        self.0.acts.send("key behind", Behind)
    }
    fn fg_key(&self, _: &Guard, _: &Aimed<Self, Key>) -> Sent {
        self.0.acts.send("key in front", Front)
    }

    async fn control_insert_text(&self, _: &mut Aimed<Self, Text>) -> Result<Attempt, Refusal> {
        self.0.acts.attempt()
    }
    async fn bg_text(&self, _: Aimed<Self, Text>) -> Sent {
        self.0.acts.send("text behind", Behind)
    }
    fn fg_text(&self, _: &Guard, _: &Aimed<Self, Text>) -> Sent {
        self.0.acts.send("text in front", Front)
    }

    async fn control_menu(&self, _: &Menu) -> Result<Attempt, Refusal> {
        self.0.acts.attempt()
    }
    fn menu_front(&self, _: &Menu) -> Result<&'static str, Refusal> {
        Ok("menu")
    }
    fn fg_menu(&self, _: &Guard, _: &Menu) -> Sent {
        self.0.acts.send("menu in front", Front)
    }
}

/// Announces at once, so that nothing here waits for a silent field.
struct Now(u32);
impl Now {
    fn wait(&mut self, limit: std::time::Duration) {
        self.0 += 1;
        if self.0 > 2 {
            std::thread::sleep(limit);
        }
    }
}
impl<const OS: char> Fake<OS> {
    async fn control_set_value(&self, act: &mut Aimed<Self, String>) -> Result<Written, Refusal> {
        self.write_value(&act.input.action)
    }
    fn write_value(&self, value: &str) -> Result<Written, Refusal> {
        let acts = &self.0.acts;
        if !acts.a11y {
            return Ok(Written::NeedsTyping);
        }
        let mut field = acts.field.lock().unwrap();
        if !field.stubborn {
            field.write(value);
        }
        let done = field.done;
        let committed = field.committed;
        drop(field);
        acts.send("a11y", Behind).map(|mut sent| {
            sent.record.committed = committed;
            if done {
                Written::Done(sent)
            } else {
                Written::Accepted(sent)
            }
        })
    }
    async fn type_behind(&self, act: Aimed<Self, String>) -> Sent {
        self.0.acts.say("hold keys");
        self.retype(
            &Held::Behind(&Guard {
                log: self.0.acts.log.clone(),
                acquired_on: std::thread::current().id(),
                after_blocks_on_runtime: self.0.acts.after_blocks_on_runtime,
            }),
            &act,
        )
    }
    fn typed_by(&self, _: &Held<'_, Guard, Guard>) -> ActionTransport {
        ActionTransport::LinuxXTest
    }
    fn focus_written(&self, _: &Aimed<Self, String>) -> bool {
        self.0.acts.focus_written
    }
    fn control_focus(
        &self,
        _: &Held<'_, Guard, Guard>,
        _: &Aimed<Self, String>,
    ) -> Result<(), Refusal> {
        self.0.acts.say("focus");
        if let Some(detail) = self.0.acts.focus_refused {
            return Err(Refusal::new(RefusalCode::ForegroundUnavailable, detail));
        }
        self.0.acts.field.lock().unwrap().focused = true;
        Ok(())
    }
    fn control_read_value(&self, _: &Aimed<Self, String>) -> Option<String> {
        let mut field = self.0.acts.field.lock().unwrap();
        if field.focused {
            if let Some(remaining) = field.blur_after.as_mut() {
                if *remaining == 0 {
                    field.focused = false;
                    field.blur_after = None;
                } else {
                    *remaining -= 1;
                }
            }
        }
        if let Some(remaining) = field.silent_after.as_mut() {
            if *remaining == 0 {
                field.silent = true;
                field.silent_after = None;
            } else {
                *remaining -= 1;
            }
        }
        (!field.silent).then(|| field.read())
    }
    fn watch_value(&self, _: &Aimed<Self, String>) -> Signal {
        let mut signal = Now(0);
        Box::new(move |limit| signal.wait(limit))
    }
    fn select_value(
        &self,
        _: &Held<'_, Guard, Guard>,
        _: &Aimed<Self, String>,
    ) -> Result<(), Refusal> {
        self.0.acts.say("select");
        self.0.acts.field.lock().unwrap().selected = true;
        Ok(())
    }
    fn send_text_chunk(
        &self,
        _: &Held<'_, Guard, Guard>,
        _: &Aimed<Self, String>,
        text: &str,
    ) -> Result<(), Refusal> {
        self.0.acts.say(format!("type {text}"));
        let mut field = self.0.acts.field.lock().unwrap();
        for char in text.chars().take(field.takes) {
            if std::mem::take(&mut field.selected) {
                field.text.clear();
            }
            field.text.push(char);
        }
        field.takes = field.takes.saturating_sub(text.chars().count());
        Ok(())
    }
    fn delete_selection(
        &self,
        _: &Held<'_, Guard, Guard>,
        _: &Aimed<Self, String>,
    ) -> Result<(), Refusal> {
        self.0.acts.say("delete");
        self.0.acts.field.lock().unwrap().text.clear();
        Ok(())
    }
    fn commit_value(
        &self,
        _: &Held<'_, Guard, Guard>,
        _: &Aimed<Self, String>,
    ) -> Result<Committed, Refusal> {
        self.0.acts.say("commit");
        Ok(Committed::default())
    }
    fn without_keys(&self, _: &Aimed<Self, String>) -> Option<Sent> {
        let written = self.0.acts.field.lock().unwrap().written;
        written.then(|| self.0.acts.send("write instead", Behind))
    }
}

fn os(acts: Acts) -> TestOs {
    let mut screen = Screen::default();
    screen.acts = acts;
    Fake::on(screen)
}

fn input<T>(action: T, delivery: DeliveryMode) -> Input<TestOs, T> {
    let mut call = Call::parse(&json!({}));
    call.delivery = delivery;
    Input {
        call,
        action,
        desktop: false,
        pid: 4,
        window_id: Some(9),
        element: ResolvedElement::None,
        point: None,
    }
}

fn press() -> Click {
    Click {
        button: "left".into(),
        count: 1,
        modifiers: Vec::new(),
        action: "press".into(),
        debug_image_out: None,
        recorded: None,
        hold: None,
    }
}

pub(crate) fn steps(os: &TestOs) -> Vec<String> {
    std::mem::take(&mut *os.0.acts.log.lock().unwrap())
}

const FRONT: DeliveryMode = DeliveryMode::Foreground;
const BEHIND: DeliveryMode = DeliveryMode::BackgroundStrict;

#[tokio::test]
async fn the_foreground_is_taken_once_after_the_target_is_proven_and_given_back() {
    let desk = os(Acts::default());
    let sent = desk.click(input(press(), FRONT)).await.unwrap();
    let held = [
        "aim",
        "show",
        "a11y can't",
        "take window",
        "press in front",
        "give back",
        "look",
    ];
    assert_eq!(steps(&desk), held);
    assert_eq!(sent.notes, ["A window opened."]);
    // It is given back when the input fails, too.
    let broken = os(Acts {
        fails: true,
        ..Acts::default()
    });
    assert!(broken.click(input(press(), FRONT)).await.is_err());
    assert_eq!(steps(&broken), held[..6]);
}

#[tokio::test]
async fn the_foreground_is_left_alone_when_the_target_is_reached_without_it() {
    let desk = os(Acts::default());
    desk.click(input(press(), BEHIND)).await.unwrap();
    assert_eq!(steps(&desk), ["aim", "show", "a11y can't", "press behind"]);
    let anyway = os(Acts {
        behind: true,
        ..Acts::default()
    });
    anyway.click(input(press(), FRONT)).await.unwrap();
    assert_eq!(steps(&anyway).last().unwrap(), "press behind");
    let accessible = os(Acts {
        a11y: true,
        ..Acts::default()
    });
    accessible.click(input(press(), FRONT)).await.unwrap();
    assert_eq!(steps(&accessible), ["aim", "show", "a11y"]);
}

#[tokio::test]
async fn native_delivery_keeps_the_request_even_when_the_actual_mode_differs() {
    use crate::{action_record::RequestedDelivery, driver::Outcome};
    let desk = os(Acts {
        behind: true,
        ..Acts::default()
    });
    let command = NativeCommand::Click(input(press(), FRONT));
    let Outcome::Delivered(_, _, sent, _) =
        crate::engine::execute(&desk, None, command, None, None)
            .await
            .unwrap()
    else {
        panic!("expected a delivered click");
    };
    assert_eq!(
        sent.record.requested_delivery,
        RequestedDelivery::Foreground
    );
    assert_eq!(sent.record.actual_delivery, Some(Behind));
}

#[tokio::test]
async fn both_kinds_of_drag_take_the_same_path() {
    for (delivery, step) in [(FRONT, "drag in front"), (BEHIND, "drag behind")] {
        let desk = os(Acts::default());
        let drag_to = Drag {
            path: DragPath::through(vec![(1.0, 0.0), (5.0, 0.0)], 2),
            button: "left".into(),
            modifiers: Vec::new(),
            duration_ms: 0,
        };
        let mut call = input(drag_to, delivery);
        call.point = Some((1.0, 0.0));
        desk.drag(call).await.unwrap();
        let sent = format!("{step} [(6.0, 0.0), (10.0, 0.0)]");
        assert!(steps(&desk).contains(&sent));
    }
}

#[tokio::test]
async fn a_multipoint_drag_routes_all_waypoints_through_both_delivery_modes() {
    use crate::wire::Bound;

    for (delivery, mode, step) in [
        ("foreground", FRONT, "drag in front"),
        ("background", BEHIND, "drag behind"),
    ] {
        let desk = os(Acts::default());
        let drag_to = Drag {
            path: DragPath::through(vec![(0.0, 0.0), (10.0, 0.0), (10.0, 10.0)], 4),
            button: "left".into(),
            modifiers: Vec::new(),
            duration_ms: 0,
        };
        let mut call = input(drag_to, mode);
        call.point = Some((0.0, 0.0));
        desk.drag(call).await.unwrap();
        let sent = format!("{step} [(10.0, 0.0), (20.0, 0.0), (20.0, 10.0), (20.0, 20.0)]");
        assert!(steps(&desk).contains(&sent));

        let session = with_tools(&desk, &[Operation::Drag]).session(Default::default());
        let result = session
            .invoke(
                "drag",
                json!({
                    "pid": 1,
                    "window_id": 2,
                    "path": [[0, 0], [10, 0], [10, 10]],
                    "steps": 4,
                    "duration_ms": 0,
                    "delivery_mode": delivery,
                }),
                crate::command::Pixels::Screenshot,
                false,
            )
            .await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        assert!(steps(&desk).contains(&sent));
    }
}

#[tokio::test]
async fn drag_rejects_malformed_or_ambiguous_paths_before_dispatch() {
    let desk = os(Acts::default());
    let tool = TestOperation::new(desk.clone(), Operation::Drag);
    let too_long: Vec<serde_json::Value> =
        (0..=MAX_DRAG_WAYPOINTS).map(|i| json!([i, i])).collect();
    for bad in [
        json!({"pid": 1, "window_id": 2, "path": [[0, 0]]}),
        json!({"pid": 1, "window_id": 2, "path": []}),
        json!({"pid": 1, "window_id": 2, "path": [[0, 0], [1]]}),
        json!({"pid": 1, "window_id": 2, "path": [[0, 0], ["x", 1]]}),
        json!({"pid": 1, "window_id": 2, "path": too_long}),
        json!({"pid": 1, "window_id": 2, "path": [[0, 0], [5, 5]], "from_x": 0}),
        json!({"pid": 1, "window_id": 2, "path": [[0, 0], [5, 5]], "to_y": 5}),
        json!({"scope": "desktop", "path": [[0, 0], [5, 5]], "from_x": 0, "from_y": 0, "to_x": 5, "to_y": 5}),
        json!({"scope": "desktop", "path": [[0, 0]]}),
        json!({"pid": 1, "window_id": 2}),
    ] {
        let result = tool.invoke(bad.clone()).await;
        assert_eq!(result.is_error, Some(true), "expected refusal for {bad}");
        let code = result
            .structured_content
            .as_ref()
            .and_then(|s| s["code"].as_str());
        assert_eq!(
            code,
            Some("invalid_arguments"),
            "bad code for {bad}: {result:?}"
        );
        assert!(steps(&desk).is_empty(), "refused drag must not touch OS");
    }
}

/// The click that places the focus is a whole action of its own, and ends
/// before the keys take the foreground.
#[tokio::test]
async fn keys_at_a_point_follow_a_click_there() {
    let desk = os(Acts::default());
    let text = Text {
        text: "hi".into(),
        delay_ms: None,
        locked: false,
    };
    let mut call = input(text, FRONT);
    call.point = Some((1.0, 2.0));
    desk.type_text(call).await.unwrap();
    let steps = steps(&desk).join(", ");
    let place = "aim, show, aim, show, a11y can't, take window, press in front, give back, look";
    let keys = "a11y can't, take window, text in front, give back, look";
    assert_eq!(steps, format!("{place}, {keys}"));
}

#[tokio::test]
async fn a_menu_goes_to_the_front_only_when_accessibility_can_t_choose() {
    let choose = || Menu {
        pid: 4,
        window_id: 9,
        path: vec!["File".into()],
        delivery: BEHIND,
        prompt: crate::security_prompt::PromptInput::Refuse,
    };
    let desk = os(Acts::default());
    desk.invoke_menu(choose()).await.unwrap();
    let held = [
        "a11y can't",
        "take menu",
        "menu in front",
        "give back",
        "look",
    ];
    assert_eq!(steps(&desk), held);
    let accessible = os(Acts {
        a11y: true,
        ..Acts::default()
    });
    accessible.invoke_menu(choose()).await.unwrap();
    assert_eq!(steps(&accessible), ["a11y"]);
}

fn field(text: &str, takes: usize) -> TextField {
    TextField {
        text: text.to_owned(),
        takes,
        ..TextField::default()
    }
}

async fn typed(field: TextField, value: &str, delivery: DeliveryMode) -> (Sent, Vec<String>) {
    let desk = os(Acts {
        field: Mutex::new(field),
        ..Acts::default()
    });
    let sent = desk.set_value(input(value.to_owned(), delivery)).await;
    (sent, steps(&desk).split_off(2))
}

#[tokio::test]
async fn an_accepted_write_counts_once_the_control_shows_it() {
    let desk = os(Acts {
        a11y: true,
        ..Acts::default()
    });
    let sent = desk
        .set_value(input("40".to_owned(), BEHIND))
        .await
        .unwrap();
    assert_eq!(steps(&desk), ["aim", "show", "a11y"]);
    assert_eq!(
        sent.record.evidence[0].kind,
        EvidenceKind::AccessibilityReadback
    );

    let field = TextField {
        text: "10".into(),
        stubborn: true,
        ..TextField::default()
    };
    let desk = os(Acts {
        a11y: true,
        field: Mutex::new(field),
        ..Acts::default()
    });
    let sent = desk.set_value(input("40".to_owned(), BEHIND)).await;
    let sent = sent.unwrap();
    assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop);
    assert_eq!(sent.notes, [notes::reads_back("10")]);
}

#[tokio::test]
async fn a_value_is_typed_over_the_old_one_after_its_first_key_showed() {
    for (delivery, hold) in [(BEHIND, "hold keys"), (FRONT, "take window")] {
        let (sent, steps) = typed(field("old", 9), "new", delivery).await;
        let sent = sent.unwrap();
        let all = [
            hold,
            "focus",
            "select",
            "type n",
            "type ew",
            "commit",
            "give back",
        ];
        assert_eq!(steps[..7], all);
        assert_eq!(sent.record.delivered_count, Some(3));
        assert_eq!(sent.record.evidence.len(), 1);
    }
}

/// Seeing "a" proves no key when "a" was there before.
#[tokio::test]
async fn old_text_that_looks_like_the_first_key_is_deleted_first() {
    let (sent, steps) = typed(field("a", 9), "ab", BEHIND).await;
    assert!(sent.is_ok());
    assert_eq!(steps[2..6], ["select", "delete", "type a", "type b"]);
    let (sent, steps) = typed(field("old", 9), "", BEHIND).await;
    assert!(sent.is_ok());
    assert_eq!(steps[2..5], ["select", "delete", "commit"]);
    assert!(!needs_clear("", "a") && !needs_clear("ab", "a") && needs_clear("a", "ab"));
}

fn needs_clear(current: &str, value: &str) -> bool {
    value::needs_clear_first(current, value)
}

#[tokio::test]
async fn typing_stops_when_the_first_key_never_shows() {
    let (sent, steps) = typed(field("old", 0), "new", BEHIND).await;
    let refusal = sent.unwrap_err();
    assert_eq!(refusal.fault().unwrap().reason, Some("keys_not_received"));
    assert_eq!(refusal.fault().unwrap().effect, Effect::Failed);
    assert_eq!(steps[2..], ["select", "type n", "give back"]);
    let writable = TextField {
        written: true,
        ..field("old", 0)
    };
    let (sent, steps) = typed(writable, "new", BEHIND).await;
    assert!(sent.is_ok());
    assert_eq!(steps[3..], ["type n", "write instead", "give back"]);
}

#[tokio::test]
async fn text_that_did_not_all_show_is_never_called_a_success() {
    let (sent, _) = typed(field("", 1), "ab", BEHIND).await;
    let refusal = sent.unwrap_err();
    assert_eq!(refusal.fault().unwrap().effect, Effect::Uncertain);
}

#[tokio::test]
async fn a_field_that_never_says_what_it_holds_takes_the_value_unseen() {
    let silent = TextField {
        silent: true,
        ..field("", 9)
    };
    let (sent, steps) = typed(silent, "secret", BEHIND).await;
    assert!(sent.unwrap().record.evidence.is_empty());
    assert_eq!(steps[2..5], ["select", "type secret", "commit"]);
}

#[tokio::test]
async fn a_direct_foreground_write_focuses_the_control_when_requested() {
    for (done, expected_effect) in [
        (false, ActionEffect::Confirmed),
        (true, ActionEffect::Unverifiable),
    ] {
        let desk = os(Acts {
            a11y: true,
            focus_written: true,
            field: Mutex::new(TextField {
                done,
                ..TextField::default()
            }),
            ..Acts::default()
        });
        let sent = desk
            .set_value(input("https://example.com".to_owned(), FRONT))
            .await
            .unwrap();
        assert_eq!(
            steps(&desk),
            [
                "aim",
                "show",
                "a11y",
                "take window",
                "focus",
                "give back",
                "look",
            ],
            "done={done}"
        );
        assert_eq!(sent.record.effect, expected_effect, "done={done}");
        assert_eq!(sent.record.committed, None, "done={done}");
        assert_eq!(sent.notes, ["A window opened."], "done={done}");
    }
}

/// Set "C:\\new" in front, in a reload-prone field with these traits. Returns
/// the outcome, the steps after the first write and what the field holds in the end.
async fn set_in_front(mut field: TextField) -> (DeliveryOutcome, Vec<String>, String) {
    field.watch_reload = true;
    let desk = os(Acts {
        a11y: true,
        focus_written: true,
        field: Mutex::new(field),
        ..Acts::default()
    });
    let sent = desk
        .set_value(input("C:\\new".to_owned(), FRONT))
        .await
        .unwrap();
    let held = desk.0.acts.field.lock().unwrap().text.clone();
    (sent, steps(&desk)[3..].to_vec(), held)
}

const REWRITTEN: &str = "The app replaced the value on focus, so it was written again.";

#[tokio::test]
async fn a_value_the_focus_replaced_is_written_once_more() {
    for (label, reload_after, grabs_focus, expected_steps) in [
        (
            "at once",
            1,
            false,
            &["take window", "focus", "a11y", "give back", "look"][..],
        ),
        (
            "some frames later",
            2,
            false,
            &["take window", "focus", "a11y", "give back", "look"][..],
        ),
        (
            "before the write is confirmed",
            0,
            true,
            &["take window", "a11y", "give back", "look"][..],
        ),
        (
            "after a write that took the focus",
            2,
            true,
            &["take window", "focus", "a11y", "give back", "look"][..],
        ),
    ] {
        let (sent, steps, held) = set_in_front(TextField {
            reloads: vec!["C:\\old"],
            reload_after,
            grabs_focus,
            ..TextField::default()
        })
        .await;
        assert_eq!(held, "C:\\new", "{label}");
        assert_eq!(steps, expected_steps, "{label}");
        assert_eq!(sent.record.effect, ActionEffect::Confirmed, "{label}");
        assert_eq!(sent.notes, [REWRITTEN, "A window opened."], "{label}");
    }
}

#[tokio::test]
async fn a_value_lost_twice_is_never_reported_as_verified() {
    let (sent, steps, held) = set_in_front(TextField {
        reloads: vec!["C:\\old"; 2],
        reload_after: 1,
        ..TextField::default()
    })
    .await;
    assert_eq!(held, "C:\\old");
    assert_eq!(steps, ["take window", "focus", "a11y", "give back", "look"]);
    assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop);
    assert!(sent.record.evidence.is_empty());
    assert!(
        sent.notes.contains(&notes::reads_back("C:\\old").into()),
        "{:?}",
        sent.notes
    );
}

#[tokio::test]
async fn a_failed_second_write_leaves_nothing_confirmed() {
    let desk = os(Acts {
        a11y: true,
        focus_written: true,
        rewrite_refused: Some("the target lost the front"),
        field: Mutex::new(TextField {
            watch_reload: true,
            reloads: vec!["C:\\old"],
            reload_after: 1,
            ..TextField::default()
        }),
        ..Acts::default()
    });
    let sent = desk.set_value(input("C:\\new".to_owned(), FRONT)).await;
    let sent = sent.unwrap();
    assert_eq!(
        steps(&desk)[3..],
        ["take window", "focus", "give back", "look"]
    );
    assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop);
    assert!(sent.record.evidence.is_empty());
    assert_eq!(sent.notes[0], notes::reads_back("C:\\old"));
}

#[tokio::test]
async fn a_control_that_lost_focus_to_a_sibling_is_not_overwritten() {
    let (sent, steps, held) = set_in_front(TextField {
        reloads: vec!["C:\\user"],
        reload_after: 1,
        blur_on_reload: true,
        ..TextField::default()
    })
    .await;
    assert_eq!(held, "C:\\user");
    assert_eq!(steps, ["take window", "focus", "give back", "look"]);
    assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop);
    assert!(sent.record.evidence.is_empty());
    assert_eq!(sent.notes[0], notes::reads_back("C:\\user"));
}

#[tokio::test]
async fn a_numeric_text_replacement_within_float_tolerance_is_never_confirmed() {
    for (label, field) in [
        (
            "delayed after focus",
            TextField {
                watch_reload: true,
                reloads: vec!["12345679", "12345679"],
                reload_after: 1,
                ..TextField::default()
            },
        ),
        (
            "synchronous during rewrite",
            TextField {
                watch_reload: true,
                reloads_on_write: vec!["87654321", "12345679"],
                grabs_focus: true,
                ..TextField::default()
            },
        ),
    ] {
        let desk = os(Acts {
            a11y: true,
            focus_written: true,
            field: Mutex::new(field),
            ..Acts::default()
        });
        let sent = desk
            .set_value(input("12345678".to_owned(), FRONT))
            .await
            .unwrap();
        assert_eq!(
            desk.0.acts.field.lock().unwrap().text,
            "12345679",
            "{label}"
        );
        assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop, "{label}");
        assert!(sent.record.evidence.is_empty(), "{label}");
        assert!(
            sent.notes.contains(&notes::reads_back("12345679").into()),
            "{label}: {:?}",
            sent.notes
        );
    }
}

#[tokio::test]
async fn a_watched_numeric_edit_after_blur_neither_reclaims_focus_nor_overwrites() {
    let desk = os(Acts {
        a11y: true,
        focus_written: true,
        field: Mutex::new(TextField {
            watch_reload: true,
            reloads_on_write: vec!["12345679"],
            grabs_focus: true,
            blur_on_reload: true,
            ..TextField::default()
        }),
        ..Acts::default()
    });
    let sent = desk
        .set_value(input("12345678".to_owned(), FRONT))
        .await
        .unwrap();
    assert_eq!(desk.0.acts.field.lock().unwrap().text, "12345679");
    assert!(!desk.0.acts.field.lock().unwrap().focused);
    assert_eq!(steps(&desk), ["aim", "show", "a11y"]);
    assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop);
    assert!(sent.record.evidence.is_empty());
}

#[tokio::test]
async fn losing_focus_while_watching_unchanged_text_marks_commit_unproven() {
    for (label, field, expected_effect) in [
        (
            "confirmed",
            TextField {
                blur_after: Some(2),
                ..TextField::default()
            },
            ActionEffect::Confirmed,
        ),
        (
            "unverifiable after rewrite",
            TextField {
                reloads: vec!["C:\\old"],
                reload_after: 0,
                silent_after: Some(3),
                blur_after: Some(1),
                ..TextField::default()
            },
            ActionEffect::Unverifiable,
        ),
    ] {
        let (sent, _, _) = set_in_front(field).await;
        assert_eq!(sent.record.effect, expected_effect, "{label}");
        assert_eq!(
            sent.record.committed,
            Some(ActionCommit::Unproven),
            "{label}"
        );
        assert!(
            sent.notes
                .iter()
                .any(|note| note.contains("keyboard focus could not be confirmed")),
            "{label}: {:?}",
            sent.notes
        );
    }
}

#[tokio::test]
async fn unavailable_readback_during_watch_clears_confirmation_and_marks_unproven() {
    for (label, field) in [
        (
            "after first write",
            TextField {
                silent_after: Some(2),
                ..TextField::default()
            },
        ),
        (
            "during retry confirmation with focus retained",
            TextField {
                reloads: vec!["C:\\old"],
                reload_after: 0,
                silent_after: Some(3),
                ..TextField::default()
            },
        ),
        (
            "after second reload",
            TextField {
                reloads: vec!["C:\\old"],
                reload_after: 0,
                silent_after: Some(5),
                ..TextField::default()
            },
        ),
    ] {
        let (sent, _, _) = set_in_front(field).await;
        assert_eq!(sent.record.effect, ActionEffect::Unverifiable, "{label}");
        assert!(sent.record.evidence.is_empty(), "{label}");
        assert_eq!(
            sent.record.committed,
            Some(ActionCommit::Unproven),
            "{label}"
        );
    }
}

#[tokio::test]
async fn a_cancelled_request_never_rewrites_a_watched_value() {
    for (label, field, expected_text, expected_effect) in [
        (
            "delayed reload",
            TextField {
                watch_reload: true,
                reloads: vec!["C:\\old"],
                reload_after: 1,
                ..TextField::default()
            },
            "C:\\new",
            ActionEffect::Confirmed,
        ),
        (
            "fast replacement",
            TextField {
                watch_reload: true,
                reloads_on_write: vec!["C:\\old"],
                grabs_focus: true,
                ..TextField::default()
            },
            "C:\\old",
            ActionEffect::SuspectedNoop,
        ),
    ] {
        let desk = os(Acts {
            a11y: true,
            focus_written: true,
            field: Mutex::new(field),
            ..Acts::default()
        });
        let sent = crate::desktop_state::request(async {
            crate::desktop_state::Dispatch::current().interrupt("request timed out");
            desk.set_value(input("C:\\new".to_owned(), FRONT)).await
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            desk.0.acts.field.lock().unwrap().text,
            expected_text,
            "{label}"
        );
        assert!(
            !steps(&desk)[3..].contains(&"a11y".to_owned()),
            "{label}: {:?}",
            steps(&desk)
        );
        assert_eq!(sent.record.effect, expected_effect, "{label}");
    }
}

#[tokio::test]
async fn an_excluded_control_is_neither_watched_nor_written_again() {
    // Ordinary non-reload-prone control, native-judged write, or already focused.
    for (label, watch_reload, done, focused, reads) in [
        ("ordinary", false, false, false, 2),
        ("native", true, true, false, 0),
        ("focused", true, false, true, 2),
    ] {
        let desk = os(Acts {
            a11y: true,
            focus_written: true,
            field: Mutex::new(TextField {
                watch_reload,
                done,
                focused,
                reloads: vec!["C:\\old"],
                reload_after: 2,
                ..TextField::default()
            }),
            ..Acts::default()
        });
        let sent = desk.set_value(input("C:\\new".to_owned(), FRONT)).await;
        assert_eq!(sent.unwrap().notes, ["A window opened."], "{label}");
        assert_eq!(
            steps(&desk)[2..],
            ["a11y", "take window", "focus", "give back", "look"],
            "{label}"
        );
        // Only the reads that confirm the first write.
        assert_eq!(desk.0.acts.field.lock().unwrap().reads, reads, "{label}");
    }
}

#[tokio::test]
async fn a_refused_foreground_still_takes_back_a_value_that_is_gone() {
    for (reloads, effect) in [
        (vec!["C:\\old"], ActionEffect::SuspectedNoop),
        (vec![], ActionEffect::Confirmed),
    ] {
        let desk = os(Acts {
            a11y: true,
            focus_written: true,
            front_refused: Some("Windows kept another window in front"),
            field: Mutex::new(TextField {
                watch_reload: true,
                grabs_focus: true,
                reloads,
                reload_after: 2,
                ..TextField::default()
            }),
            ..Acts::default()
        });
        let sent = desk.set_value(input("C:\\new".to_owned(), FRONT)).await;
        let sent = sent.unwrap();
        assert_eq!(steps(&desk)[2..], ["a11y", "take window"]);
        assert_eq!(sent.record.effect, effect);
        assert_eq!(sent.record.committed, Some(ActionCommit::Unproven));
        assert_eq!(
            sent.record.evidence.is_empty(),
            effect == ActionEffect::SuspectedNoop
        );
    }
}

#[tokio::test]
async fn a_direct_write_never_takes_focus_in_background_or_without_opt_in_or_on_noop() {
    for (label, delivery, focus_written, behind, stubborn) in [
        (
            "background preferred",
            DeliveryMode::BackgroundPreferred,
            true,
            false,
            false,
        ),
        ("background strict", BEHIND, true, false, false),
        ("foreground without opt-in", FRONT, false, false, false),
        ("foreground without front target", FRONT, true, true, false),
        ("foreground suspected noop", FRONT, true, false, true),
    ] {
        let desk = os(Acts {
            a11y: true,
            focus_written,
            behind,
            field: Mutex::new(TextField {
                text: "before".into(),
                stubborn,
                ..TextField::default()
            }),
            ..Acts::default()
        });
        let sent = desk
            .set_value(input("after".to_owned(), delivery))
            .await
            .unwrap();
        assert_eq!(steps(&desk), ["aim", "show", "a11y"], "{label}");
        assert_eq!(sent.record.committed, None, "{label}");
        if stubborn {
            assert_eq!(sent.record.effect, ActionEffect::SuspectedNoop, "{label}");
        }
    }
}

#[tokio::test]
async fn an_unconfirmed_post_write_focus_keeps_the_write_and_marks_commit_unproven() {
    use cua_driver_contract::ActionCommit;

    let unfocusable = os(Acts {
        a11y: true,
        focus_written: true,
        focus_refused: Some("element [3] is not keyboard-focusable"),
        field: Mutex::new(TextField {
            done: true,
            ..TextField::default()
        }),
        ..Acts::default()
    });
    let sent = unfocusable
        .set_value(input("after".to_owned(), FRONT))
        .await
        .unwrap();
    assert_eq!(
        steps(&unfocusable),
        [
            "aim",
            "show",
            "a11y",
            "take window",
            "focus",
            "give back",
            "look",
        ]
    );
    assert_eq!(sent.record.effect, ActionEffect::Unverifiable);
    assert_eq!(sent.record.committed, Some(ActionCommit::Unproven));
    assert_eq!(
        sent.notes[0],
        "The value was written, but keyboard focus could not be confirmed \
         (element [3] is not keyboard-focusable); a following key may go elsewhere."
    );
    assert_eq!(sent.notes[1], "A window opened.");

    let locked = os(Acts {
        a11y: true,
        focus_written: true,
        front_refused: Some("Windows kept another window in front"),
        ..Acts::default()
    });
    let sent = locked
        .set_value(input("after".to_owned(), FRONT))
        .await
        .unwrap();
    assert_eq!(steps(&locked), ["aim", "show", "a11y", "take window"]);
    assert_eq!(sent.record.effect, ActionEffect::Confirmed);
    assert_eq!(sent.record.committed, Some(ActionCommit::Unproven));
    assert!(
        sent.notes[0].contains("Windows kept another window in front"),
        "{:?}",
        sent.notes
    );

    let preserved = os(Acts {
        a11y: true,
        focus_written: true,
        focus_refused: Some("provider refused"),
        field: Mutex::new(TextField {
            done: true,
            committed: Some(ActionCommit::NotCommitted),
            ..TextField::default()
        }),
        ..Acts::default()
    });
    let sent = preserved
        .set_value(input("after".to_owned(), FRONT))
        .await
        .unwrap();
    assert_eq!(sent.record.committed, Some(ActionCommit::NotCommitted));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_after_runs_inside_in_turn_not_on_a_tokio_worker() {
    tokio::spawn(async {
        let clicked = os(Acts {
            after_blocks_on_runtime: true,
            ..Acts::default()
        });
        let sent = clicked.click(input(press(), FRONT)).await.unwrap();
        assert_eq!(sent.notes, ["A window opened."]);
        assert!(steps(&clicked).ends_with(&["give back".to_owned(), "look".to_owned()]));

        for focus_refused in [None, Some("element is not keyboard-focusable")] {
            let written = os(Acts {
                a11y: true,
                focus_written: true,
                focus_refused,
                after_blocks_on_runtime: true,
                ..Acts::default()
            });
            let sent = written
                .set_value(input("after".to_owned(), FRONT))
                .await
                .unwrap();
            assert_eq!(
                sent.notes.last().map(AsRef::as_ref),
                Some("A window opened."),
                "focus_refused={focus_refused:?}"
            );
            assert!(
                steps(&written).ends_with(&["give back".to_owned(), "look".to_owned()]),
                "focus_refused={focus_refused:?}"
            );
        }
    })
    .await
    .unwrap();
}

pub(crate) fn with_tools(desk: &TestOs, tools: &[Operation]) -> Arc<crate::Driver<TestOs>> {
    let mut driver = crate::Driver::new(desk.clone(), Default::default());
    for op in tools {
        driver.services.operations.insert(op.name().into(), *op);
        driver.services.describe(op.definition(TestOs::PLATFORM));
    }
    Arc::new(driver)
}
async fn call(
    session: &crate::Session<TestOs>,
    name: &str,
    args: serde_json::Value,
) -> crate::protocol::ToolResult {
    use crate::wire::Bound;
    session
        .invoke(name, args, crate::command::Pixels::Screenshot, false)
        .await
}
pub(crate) async fn button(
    session: &crate::Session<TestOs>,
    window: u64,
    name: &str,
    hold: &str,
) -> bool {
    let reply = call(
        session,
        "click",
        json!({"pid":1,"window_id":window,"x":2,"y":3,"hold":hold,"button":name}),
    )
    .await;
    reply.is_error != Some(true)
}
#[tokio::test]
async fn a_hold_is_owned_until_matching_up_or_session_drop() {
    let desk = os(Acts::default());
    let driver = with_tools(&desk, &[Operation::Click]);
    let first = driver.session(Default::default());
    let second = driver.session(Default::default());
    assert!(button(&first, 2, "left", "down").await);
    assert!(!button(&second, 2, "left", "up").await);
    assert!(!button(&second, 2, "left", "down").await);
    assert!(!button(&first, 3, "left", "up").await);
    assert!(!button(&first, 2, "left", "down").await);
    assert!(button(&first, 2, "left", "up").await);
    assert!(!button(&first, 2, "left", "up").await);
    assert!(button(&second, 2, "left", "down").await);
    drop(first);
    assert_eq!(steps(&desk), ["down left", "up left", "down left"]);
    drop(second);
    assert_eq!(steps(&desk), ["up left"]);
}
#[tokio::test]
async fn a_failed_release_stays_owned_until_cleanup_retries_it() {
    use std::sync::atomic::Ordering;
    let desk = os(Acts::default());
    let driver = with_tools(&desk, &[Operation::Click]);
    let first = driver.session(Default::default());
    let second = driver.session(Default::default());
    assert!(button(&first, 2, "left", "down").await);
    desk.0
        .acts
        .refuse_release_once
        .store(true, Ordering::Relaxed);
    assert!(!button(&first, 2, "left", "up").await);
    assert!(!button(&second, 2, "left", "down").await);
    first.end();
    assert_eq!(steps(&desk), ["down left", "up left"]);
    assert!(button(&second, 2, "left", "down").await);
    drop(second);
    assert_eq!(steps(&desk), ["down left", "up left"]);
}

#[tokio::test]
async fn a_lost_press_reply_requires_an_up_even_if_immediate_release_fails() {
    let desk = os(Acts {
        uncertain_press: true,
        ..Acts::default()
    });
    let driver = with_tools(&desk, &[Operation::Click]);
    let first = driver.session(Default::default());
    assert!(!button(&first, 2, "left", "down").await);
    assert_eq!(steps(&desk), ["down left", "up left"]);
    desk.0
        .acts
        .refuse_release_once
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(!button(&first, 2, "left", "down").await);
    first.end();
    assert_eq!(steps(&desk), ["down left", "up left"]);
}

#[tokio::test]
async fn cleanup_retries_a_failed_release_before_returning_the_button() {
    let desk = TestOs::default();
    let driver = with_tools(&desk, &[Operation::Click]);
    let session = driver.session(Default::default());
    assert!(button(&session, 2, "right", "down").await);
    desk.0
        .acts
        .refuse_release_once
        .store(true, std::sync::atomic::Ordering::Relaxed);
    drop(session);
    assert_eq!(steps(&desk), ["down right", "up right"]);
    assert!(button(&driver.session(Default::default()), 2, "right", "down").await);
}

#[tokio::test]
async fn invalid_holds_send_no_input() {
    let desk = os(Acts::default());
    let session = with_tools(&desk, &[Operation::Click]).session(Default::default());
    for (field, value) in [
        ("hold", json!("other")),
        ("count", json!(2)),
        ("count", json!("two")),
        ("action", json!(false)),
        ("modifier", json!(["ctrl"])),
        ("delivery_mode", json!("foreground")),
    ] {
        let mut args = json!({"pid":1,"window_id":2,"x":1,"y":1,"hold":"down"});
        args[field] = value;
        assert_eq!(call(&session, "click", args).await.is_error, Some(true));
    }
    assert!(steps(&desk).is_empty());
}

#[tokio::test]
async fn cropped_window_and_desktop_map_clicks_and_every_drag_waypoint() {
    for desktop in [false, true] {
        let desk = TestOs::default();
        let session = with_tools(
            &desk,
            &[
                Operation::Window,
                Operation::Desktop,
                Operation::Click,
                Operation::Drag,
                Operation::Scroll,
                Operation::Hover,
                Operation::TypeText,
                Operation::PressKey,
            ],
        )
        .session(Default::default());
        let mut read = json!({"region":{"x":2,"y":1,"width":4,"height":2},"max_image_dimension":2});
        let mut action = json!({});
        let tool = if desktop {
            action["scope"] = json!("desktop");
            "get_desktop_state"
        } else {
            for a in [&mut read, &mut action] {
                a["pid"] = json!(4);
                a["window_id"] = json!(9);
            }
            "get_window_state"
        };
        let capture = || async {
            let r = call(&session, tool, read.clone()).await;
            assert_ne!(r.is_error, Some(true), "{r:?}");
            let fields = r.structured_content.unwrap();
            assert_eq!(fields["screenshot_width"], 2);
            assert_eq!(fields["screenshot_height"], 1);
            assert_eq!(fields["screenshot_region"]["x"], 2.);
            fields["capture_id"].as_str().unwrap().to_owned()
        };
        let id = capture().await;
        let mut click = action.clone();
        click["x"] = json!(1);
        click["y"] = json!(0.5);
        for named in [false, true] {
            if named {
                click["capture_id"] = json!(id);
            }
            let r = call(&session, "click", click.clone()).await;
            assert_ne!(r.is_error, Some(true), "{r:?}");
            assert_eq!(desk.0.acts.aimed.lock().unwrap().pop(), Some((4., 2.)));
        }
        assert_eq!(call(&session, "click", click).await.is_error, Some(true));
        if !desktop {
            for hold in ["down", "up"] {
                let held = json!({"pid":4,"window_id":9,"x":1,"y":0.5,"hold":hold,"capture_id":capture().await});
                let reply = call(&session, "click", held).await;
                assert_ne!(reply.is_error, Some(true), "{reply:?}");
                assert_eq!(desk.0.acts.aimed.lock().unwrap().pop(), Some((4., 2.)));
            }
        }
        let mut drag = action.clone();
        drag["coordinate_space"] = json!({"width":4,"height":2});
        drag["steps"] = json!(2);
        let id = capture().await;
        drag["capture_id"] = json!(id);
        drag["path"] = json!([[0, 0], [4, 1], [3, 0]]);
        assert_eq!(
            call(&session, "drag", drag.clone()).await.is_error,
            Some(true)
        );
        drag["path"] = json!([[0, 0], [1, 1], [3, 0]]);
        for named in [true, false] {
            if !named {
                drag.as_object_mut().unwrap().remove("capture_id");
            }
            let r = call(&session, "drag", drag.clone()).await;
            assert_ne!(r.is_error, Some(true), "{r:?}");
            assert!(steps(&desk)
                .iter()
                .any(|x| x == "drag behind [(3.0, 2.0), (5.0, 1.0)]"));
        }
        for (name, extra) in [
            ("hover", json!({})),
            ("scroll", json!({"direction":"down"})),
            ("type_text", json!({"text":"hi"})),
            ("press_key", json!({"key":"a"})),
        ] {
            let mut request = action.clone();
            request
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            request["x"] = json!(1);
            request["y"] = json!(0.5);
            for named in [false, true] {
                if named {
                    request["capture_id"] = json!(capture().await);
                }
                let r = call(&session, name, request.clone()).await;
                assert_ne!(r.is_error, Some(true), "{r:?}");
                assert_eq!(
                    desk.0.acts.aimed.lock().unwrap().pop(),
                    Some((4., 2.)),
                    "{name}"
                );
            }
        }
    }
}

#[tokio::test]
async fn nested_regions_compose_and_invalid_regions_never_publish() {
    let session = with_tools(&TestOs::default(), &[Operation::Window, Operation::Click])
        .session(Default::default());
    let mut read = json!({"pid":4,"window_id":9,"region":{"x":2,"y":0,"width":6,"height":4},"max_image_dimension":3});
    let fields = call(&session, "get_window_state", read.clone())
        .await
        .structured_content
        .unwrap();
    read["capture_id"] = fields["capture_id"].clone();
    read["max_image_dimension"] = json!(0);
    for bad in [
        json!({"x":1,"y":0,"width":3,"height":1}),
        json!({"x":-1,"y":0,"width":1,"height":1}),
        json!({"x":0,"y":0,"width":0,"height":1}),
        json!({"x":0,"y":0,"width":1,"height":null}),
    ] {
        read["region"] = bad;
        let r = call(&session, "get_window_state", read.clone()).await;
        assert_eq!(r.is_error, Some(true), "{r:?}");
        assert_eq!(r.structured_content.unwrap()["code"], "invalid_arguments");
    }
    read["region"] = json!({"x":1,"y":0,"width":1,"height":1});
    let fields = call(&session, "get_window_state", read.clone())
        .await
        .structured_content
        .unwrap();
    assert_eq!(
        fields["screenshot_region"],
        json!({"x":4.0,"y":0.0,"width":2.0,"height":2.0})
    );
    read.as_object_mut().unwrap().remove("capture_id");
    read["coordinate_space"] = json!({"width":2,"height":2});
    let fields = call(&session, "get_window_state", read)
        .await
        .structured_content
        .unwrap();
    assert_eq!(fields["screenshot_region"]["x"], 5.);
    assert_eq!(fields["screenshot_width"], 1);
}
