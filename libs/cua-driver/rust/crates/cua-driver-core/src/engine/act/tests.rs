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
    /// Texts the app puts back, each over one value, once the field has the focus.
    reloads: Vec<&'static str>,
    /// Reads that still show the value before the app puts its text back.
    reload_after: usize,
    /// A write gives the field the focus by itself.
    grabs_focus: bool,
    focused: bool,
    reads: usize,
    /// Tells the test that the app put its text back, and waits for its answer.
    on_reload: Option<(
        tokio::sync::oneshot::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
}

impl TextField {
    fn write(&mut self, text: &str) {
        self.text = text.to_owned();
        self.focused |= self.grabs_focus;
    }
    fn read(&mut self) -> String {
        self.reads += 1;
        if self.focused && !self.reloads.is_empty() {
            if self.reload_after == 0 {
                self.text = self.reloads.remove(0).to_owned();
                if let Some((reloaded, go_on)) = self.on_reload.take() {
                    reloaded.send(()).unwrap();
                    go_on.recv().unwrap();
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
            !field.done && !field.focused
        };
        let written = self.control_set_value(&mut act).await?;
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
                os.control_focus(&Held::Front(guard), &aimed)?;
                if watched {
                    aimed.keep(os, sent, read, watch, || {
                        if let Some(detail) = os.0.acts.rewrite_refused {
                            return Err(Refusal::new(RefusalCode::ForegroundUnavailable, detail));
                        }
                        os.write_value(&aimed.input.action)
                    });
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

        let session = with_tools(&desk, &[Operation::Drag]).session(crate::Policy::allow_all());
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

/// Set "C:\\new" in front, in a field with these traits. Returns the outcome,
/// the steps after the first write and what the field holds in the end.
async fn set_in_front(field: TextField) -> (DeliveryOutcome, Vec<String>, String) {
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
    for (label, reload_after, grabs_focus) in [
        ("at once", 1, false),
        ("some frames later", 2, false),
        ("before the write is confirmed", 0, true),
        ("after a write that took the focus", 1, true),
    ] {
        let (sent, steps, held) = set_in_front(TextField {
            reloads: vec!["C:\\old"],
            reload_after,
            grabs_focus,
            ..TextField::default()
        })
        .await;
        assert_eq!(held, "C:\\new", "{label}");
        assert_eq!(
            steps,
            ["take window", "focus", "a11y", "give back", "look"],
            "{label}"
        );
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
async fn a_cancelled_request_never_writes_the_value_again() {
    let (reloaded, seen) = tokio::sync::oneshot::channel();
    let (go_on, wait) = std::sync::mpsc::channel();
    let desk = os(Acts {
        a11y: true,
        focus_written: true,
        field: Mutex::new(TextField {
            reloads: vec!["C:\\old"],
            reload_after: 1,
            on_reload: Some((reloaded, wait)),
            ..TextField::default()
        }),
        ..Acts::default()
    });
    let set = desk.set_value(input("C:\\new".to_owned(), FRONT));
    let mut request = Box::pin(crate::desktop_state::request(set));
    tokio::select! {
        _ = &mut request => panic!("the app put its text back too late"),
        seen = seen => seen.unwrap(),
    }
    drop(request);
    go_on.send(()).unwrap();
    let mut done = Vec::new();
    while !done.contains(&"give back".to_owned()) {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        done.extend(steps(&desk));
    }
    assert!(!done[3..].contains(&"a11y".to_owned()), "{done:?}");
    assert_eq!(desk.0.acts.field.lock().unwrap().text, "C:\\old");
}

#[tokio::test]
async fn an_excluded_control_is_neither_watched_nor_written_again() {
    // Native code judged the write, or the field had the focus before it.
    for (label, done, focused, reads) in [("native", true, false, 0), ("focused", false, true, 2)] {
        let desk = os(Acts {
            a11y: true,
            focus_written: true,
            field: Mutex::new(TextField {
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
    let mut driver = crate::Driver::new(desk.clone(), crate::Policy::allow_all());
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
async fn approved_app_rules_bind_the_resolved_recipient() {
    let mut screen = Screen::default();
    screen.executable = Some("/usr/bin/example-editor");
    let desk = Fake::on(screen);
    let driver = with_tools(&desk, &[Operation::Click, Operation::Launch]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("policy.yaml");
    let policy = |exe| {
        let doc = json!({
            "version":3, "expires_after":"8h", "idle_timeout":"30m",
            "allow":{"tools":["click","launch_app"]},
            "resources":{
                "apps":[{"executable":exe,"launch":true,"windows":"all","terminate":"driver_launched"}],
                "desktop":{"display":false}
            }
        });
        std::fs::write(&file, doc.to_string()).unwrap();
        crate::Policy::from_file(&file).unwrap()
    };
    let session = driver.session(policy("/usr/bin/example-editor"));
    let click = json!({"pid":4,"window_id":9,"x":2,"y":3});
    let launch = json!({"launch_path":"/usr/bin/example-editor"});
    for (tool, args) in [("launch_app", launch.clone()), ("click", click.clone())] {
        let ok = call(&session, tool, args).await;
        assert_ne!(ok.is_error, Some(true), "{ok:?}");
    }
    assert!(!steps(&desk).is_empty());
    let fail = |reply: crate::protocol::ToolResult| {
        assert_eq!(
            reply.structured_content.as_ref().unwrap()["refusal"]["code"],
            "permission_denied",
            "{reply:?}"
        );
    };
    for extra in [
        json!({"bundle_id":"org.example.Other"}),
        json!({"launch_path":"/other"}),
        json!({"additional_arguments":["--other"]}),
    ] {
        let mut bad = launch.clone();
        bad.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        fail(call(&session, "launch_app", bad).await);
    }
    session.set_policy(policy("/some/other/app"));
    fail(call(&session, "click", click).await);
    assert!(steps(&desk).is_empty());
}

#[tokio::test]
async fn approved_paths_check_both_the_request_and_the_filesystem() {
    let (_, driver) = monitor_desktop();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let output = root.join("images");
    std::fs::create_dir(&output).unwrap();
    let file = root.join("policy.yaml");
    let denied = output.join("private");
    let files =
        json!({"write":[{"dir":output,"recursive":true}],"read":[{"dir":output}],"deny":[denied]});
    let bad = vec![
        denied.clone(),
        output.join("../escape.png"),
        root.join("outside.png"),
    ];
    #[cfg(unix)]
    let (files, bad) = {
        use std::os::unix::fs::symlink;
        let (mut files, mut bad) = (files, bad);
        symlink(&root, output.join("link")).unwrap();
        symlink(root.join("missing.png"), output.join("broken")).unwrap();
        symlink(&output, root.join("alias")).unwrap();
        files["deny"] = json!([root.join("alias/private")]);
        bad.extend([output.join("link/escape.png"), output.join("broken")]);
        (files, bad)
    };
    for alias in ["files", "paths"] {
        let doc = json!({"version":3,"allow":["get_desktop_state", "clipboard_write"],
            "resources":{"desktop":{"display":true},(alias):files,
              "clipboard":{"system_clipboard":{"content_kind":["file_url"]}}}});
        std::fs::write(&file, doc.to_string()).unwrap();
        let policy = crate::Policy::from_file(&file).unwrap();
        let session = driver.session(policy.clone());
        let shot = |path: &std::path::Path| {
            call(
                &session,
                "get_desktop_state",
                json!({"screenshot_out_file":path}),
            )
        };
        let path = output.join(format!("{alias}.png"));
        let ok = shot(&path).await;
        assert_ne!(ok.is_error, Some(true), "{ok:?}");
        assert!(path.is_file());
        let read = |file| policy.decision("clipboard_write", &json!({"file_path":file}));
        assert_eq!(read(&path), crate::Decision::Allow);
        assert_eq!(read(&file), crate::Decision::Deny);
        for path in &bad {
            let reply = shot(path).await;
            assert_eq!(
                reply.structured_content.as_ref().unwrap()["refusal"]["code"],
                "permission_denied",
                "{path:?}: {reply:?}"
            );
            assert!(!path.exists());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn approval_cannot_follow_a_redirected_output_directory() {
    use crate::driver::{AskReply, AskRequest, PermissionUI};
    use std::{os::unix::fs::symlink, path::PathBuf};
    struct Redirect(PathBuf);
    #[async_trait::async_trait]
    impl PermissionUI for Redirect {
        async fn show_prompt(&self, _: AskRequest) -> AskReply {
            std::fs::remove_dir(&self.0).unwrap();
            symlink(self.0.parent().unwrap().parent().unwrap(), &self.0).unwrap();
            AskReply::AllowFor { ttl_ms: 60_000 }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let output = root.join("images");
    let child = output.join("child");
    std::fs::create_dir_all(&child).unwrap();
    let doc = json!({"version":3, "ask":["get_desktop_state"],
        "resources":{"desktop":{"display":true}, "files":{"write":[{"dir":output,"recursive":true}]}}});
    let file = root.join("policy.json");
    std::fs::write(&file, doc.to_string()).unwrap();
    let (_, mut driver) = monitor_desktop();
    Arc::get_mut(&mut driver).unwrap().services.ui = Some(Arc::new(Redirect(child.clone())));
    let session = driver.session(crate::Policy::from_file(&file).unwrap());
    let reply = call(
        &session,
        "get_desktop_state",
        json!({"screenshot_out_file":child.join("redirected.png")}),
    )
    .await;
    assert!(child.is_symlink());
    assert_eq!(
        reply.structured_content.unwrap()["refusal"]["code"],
        "permission_denied"
    );
    assert!(!root.join("redirected.png").exists());
}

#[tokio::test]
async fn denied_click_coordinates_take_precedence_over_missing_scope() {
    let desk = os(Acts::default());
    let policy = crate::Policy::parse(
        r#"{"rules":[{"tool":"click","decision":"allow","constraints":{"x":{"max":1920}}}]}"#,
    )
    .unwrap();
    let session = with_tools(&desk, &[Operation::Click]).session(policy);
    let click = |x| call(&session, "click", json!({"x":x, "y":100}));

    let denied = click(1921).await;
    assert_eq!(denied.is_error, Some(true));
    assert_eq!(
        denied.structured_content.unwrap()["refusal"]["code"],
        "permission_denied"
    );
    assert!(matches!(
        &denied.content[0],
        crate::protocol::Content::Text { text, .. } if text.starts_with("Permission denied:")
    ));
    assert_eq!(
        click(1920).await.structured_content.unwrap()["code"],
        "desktop_coordinate_scope_required"
    );
    assert!(steps(&desk).is_empty());
}

#[tokio::test]
async fn a_hold_is_owned_until_matching_up_or_session_drop() {
    let desk = os(Acts::default());
    let driver = with_tools(&desk, &[Operation::Click]);
    let first = driver.session(crate::Policy::allow_all());
    let second = driver.session(crate::Policy::allow_all());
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
    let first = driver.session(crate::Policy::allow_all());
    let second = driver.session(crate::Policy::allow_all());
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
    let first = driver.session(crate::Policy::allow_all());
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
    let session = driver.session(crate::Policy::allow_all());
    assert!(button(&session, 2, "right", "down").await);
    desk.0
        .acts
        .refuse_release_once
        .store(true, std::sync::atomic::Ordering::Relaxed);
    drop(session);
    assert_eq!(steps(&desk), ["down right", "up right"]);
    assert!(
        button(
            &driver.session(crate::Policy::allow_all()),
            2,
            "right",
            "down"
        )
        .await
    );
}

#[tokio::test]
async fn invalid_holds_send_no_input() {
    let desk = os(Acts::default());
    let session = with_tools(&desk, &[Operation::Click]).session(crate::Policy::allow_all());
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

/// Without its modifiers, cmd+w types a "w" and a cmd+click replaces the
/// selection, so a list that cannot be read sends nothing.
#[tokio::test]
async fn modifiers_that_cannot_be_read_send_no_input() {
    let window = json!({"pid": 4, "window_id": 9});
    let point = json!({"pid": 4, "window_id": 9, "x": 1, "y": 1});
    let path = json!({"pid": 4, "window_id": 9, "path": [[0, 0], [5, 5]]});
    let desktop_point = json!({"scope": "desktop", "x": 1, "y": 1});
    let desktop_path = json!({"scope": "desktop", "path": [[0, 0], [5, 5]]});
    let key = |name: &str| {
        let mut args = window.clone();
        args["key"] = json!(name);
        args
    };
    let desk = os(Acts::default());
    let tools = [Operation::PressKey, Operation::Click, Operation::Drag];
    let session = with_tools(&desk, &tools).session(crate::Policy::allow_all());
    for (tool, field, base) in [
        ("press_key", "modifiers", key("w")),
        ("press_key", "modifiers", key("shift+w")),
        ("click", "modifier", point),
        ("click", "modifier", desktop_point),
        ("drag", "modifier", path),
        ("drag", "modifier", desktop_path),
    ] {
        for unreadable in [
            json!("cmd"),
            json!("[\"cmd\"]"),
            json!({"cmd": true}),
            json!(["cmd", 1]),
        ] {
            let mut args = base.clone();
            args[field] = unreadable;
            let reply = call(&session, tool, args.clone()).await;
            assert_eq!(steps(&desk), [""; 0], "{tool} {args}");
            let refusal = reply.structured_content.unwrap();
            assert_eq!(refusal["code"], "invalid_arguments", "{tool} {args}");
        }
        for readable in [json!(null), json!([]), json!(["shift"])] {
            let mut args = base.clone();
            args[field] = readable;
            let reply = call(&session, tool, args.clone()).await;
            assert_ne!(reply.is_error, Some(true), "{tool} {args}: {reply:?}");
            assert!(!steps(&desk).is_empty(), "{tool} {args}");
        }
    }
}

/// An adapter skips a modifier it does not know: super+w typed a bare "w" on
/// Windows, and a cmd+click on X11 was a plain one.
#[tokio::test]
async fn a_modifier_nobody_knows_sends_no_input_and_an_alias_is_translated() {
    let desk = os(Acts::default());
    let tools = [Operation::PressKey, Operation::Click, Operation::Drag];
    let session = with_tools(&desk, &tools).session(crate::Policy::allow_all());
    let held = |reply: &crate::protocol::ToolResult| match &reply.content[0] {
        crate::protocol::Content::Text { text, .. } => text.contains("super"),
        other => panic!("{other:?}"),
    };
    for target in [
        json!({"pid": 4, "window_id": 9}),
        json!({"scope": "desktop"}),
    ] {
        for (tool, field, rest) in [
            ("press_key", "modifiers", json!({"key": "w"})),
            ("click", "modifier", json!({"x": 1, "y": 1})),
            ("drag", "modifier", json!({"path": [[0, 0], [5, 5]]})),
            (
                "drag",
                "modifier",
                json!({"from_x": 0, "from_y": 0, "to_x": 5, "to_y": 5}),
            ),
        ] {
            let mut args = target.clone();
            for (name, value) in rest.as_object().unwrap() {
                args[name] = value.clone();
            }
            args[field] = json!(["shift", "hyper"]);
            let reply = call(&session, tool, args.clone()).await;
            assert_eq!(steps(&desk), [""; 0], "{tool} {args}");
            let refusal = reply.structured_content.unwrap();
            assert_eq!(refusal["code"], "invalid_arguments", "{tool} {args}");

            args[field] = json!(["Cmd"]);
            let reply = call(&session, tool, args.clone()).await;
            assert_ne!(reply.is_error, Some(true), "{tool} {args}: {reply:?}");
            assert!(held(&reply), "{tool} {args}: {reply:?}");
            assert!(!steps(&desk).is_empty(), "{tool} {args}");
        }
    }
    let chord = json!({"pid": 4, "window_id": 9, "key": "hyper+w"});
    let refused = call(&session, "press_key", chord).await;
    assert_eq!(refused.is_error, Some(true));
    assert_eq!(steps(&desk), [""; 0]);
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
        .session(crate::Policy::allow_all());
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

fn monitor_desktop() -> (TestOs, Arc<crate::Driver<TestOs>>) {
    let desk = TestOs::default();
    let output = |name: &str, origin: Option<_>, size, scale| Monitor {
        name: name.into(),
        primary: name == "built-in",
        size: Some(size),
        scale,
        powered: origin.is_some(),
        frame_origin: origin,
    };
    *desk.0.displays.lock().unwrap() = Display::from_primary(
        "points",
        vec![
            output("left", Some((-8, 0)), (8, 4), 1.),
            output("built-in", Some((0, 0)), (4, 2), 2.),
            output("above", Some((0, -4)), (8, 4), 1.),
            output("asleep", None, (8, 4), 1.),
        ],
    )
    .unwrap();
    let driver = with_tools(
        &desk,
        &[
            Operation::Desktop,
            Operation::Click,
            Operation::Drag,
            Operation::Hover,
            Operation::Scroll,
        ],
    );
    (desk, driver)
}

async fn desktop_image(
    session: &crate::Session<TestOs>,
    read: serde_json::Value,
) -> serde_json::Value {
    let r = call(session, "get_desktop_state", read).await;
    assert_ne!(r.is_error, Some(true), "{r:?}");
    r.structured_content.unwrap()
}

#[test]
fn a_named_capture_rechecks_the_monitor_geometry_before_publishing() {
    let (desk, _driver) = monitor_desktop();
    let display = desk.display().unwrap();
    let left = display.frame(Some("left")).unwrap();
    assert!(left.check_current(left).is_ok());
    for changed in [
        DisplayFrame {
            origin: (-4, -4),
            ..left
        },
        DisplayFrame {
            screen: (4, 4),
            ..left
        },
        DisplayFrame { scale: 2., ..left },
    ] {
        assert!(left.check_current(changed).is_err());
    }
}

#[tokio::test]
async fn desktop_reads_bind_the_latest_image_per_session_and_display() {
    let (desk, driver) = monitor_desktop();
    let a = driver.session(crate::Policy::allow_all());
    let b = driver.session(crate::Policy::allow_all());
    let main = desktop_image(&a, json!({})).await;
    assert_eq!(main["display"], "primary");
    assert_eq!(main["screen_width"], 4);
    let left = desktop_image(&a, json!({"display_id":"left", "max_image_dimension":4})).await;
    assert_eq!(left["display"], "left");
    assert_eq!(left["frame_origin"], json!({"x":-8,"y":0}));
    assert_eq!(left["screenshot_width"], 4);
    desktop_image(&a, json!({"display_id":"above", "max_image_dimension":2})).await;
    desktop_image(&b, json!({"display_id":"left"})).await;
    let all = desktop_image(&a, json!({"metadata_only":"display"})).await;
    assert_eq!(all["monitors"][0]["primary"], true);
    assert_eq!(all["monitors"][1]["display_id"], "left");
    assert_eq!(all["monitors"][1]["frame_origin"], left["frame_origin"]);
    let one = desktop_image(&a, json!({"metadata_only":"display","display_id":"left"})).await;
    assert_eq!(one["frame_origin"], left["frame_origin"]);
    assert_eq!(one["monitors"].as_array().unwrap().len(), 1);
    for (session, display, expected) in [
        (&a, None, (0.5, 0.25)),
        (&a, Some("primary"), (0.5, 0.25)),
        (&a, Some("left"), (-6., 1.)),
        (&a, Some("above"), (4., -2.)),
        (&b, Some("left"), (-7., 0.5)),
    ] {
        let mut request = json!({"x":1, "y":0.5});
        if let Some(id) = display {
            request["target"] = json!({"kind":"desktop", "display_id":id});
        } else {
            request["scope"] = json!("desktop");
        }
        let r = call(session, "click", request).await;
        assert_ne!(r.is_error, Some(true), "{r:?}");
        assert_eq!(
            desk.0.acts.aimed.lock().unwrap().pop(),
            Some(expected),
            "{display:?}"
        );
    }
}

#[tokio::test]
async fn desktop_actions_apply_the_selected_origin_once_including_drag_waypoints() {
    let (desk, driver) = monitor_desktop();
    let session = driver.session(crate::Policy::allow_all());
    for (display, start, trail) in [
        ("left", (-6., 1.), "drag behind [(-4.0, 2.0), (-2.0, 0.0)]"),
        ("above", (2., -3.), "drag behind [(4.0, -2.0), (6.0, -4.0)]"),
        ("primary", (1., 0.5), "drag behind [(2.0, 1.0), (3.0, 0.0)]"),
    ] {
        for (tool, mut args) in [
            ("click", json!({"x":1,"y":0.5})),
            ("hover", json!({"x":1,"y":0.5})),
            ("scroll", json!({"x":1,"y":0.5,"direction":"down"})),
            ("drag", json!({"steps":2,"path":[[1,0.5],[2,1],[3,0]]})),
        ] {
            let img = desktop_image(
                &session,
                json!({"display_id":display,"max_image_dimension":2}),
            )
            .await;
            args["target"] = json!({"kind":"desktop","display_id":display});
            args["coordinate_space"] = json!({"width":4,"height":2});
            for explicit in [false, true] {
                if explicit {
                    args["capture_id"] = img["capture_id"].clone();
                }
                let r = call(&session, tool, args.clone()).await;
                assert_ne!(r.is_error, Some(true), "{args:?} {r:?}");
                assert_eq!(
                    desk.0.acts.aimed.lock().unwrap().pop(),
                    Some(start),
                    "{tool} {args:?}"
                );
                if tool == "drag" {
                    assert_eq!(steps(&desk).last().unwrap(), trail);
                }
            }
        }
    }
}

#[tokio::test]
async fn unavailable_displays_and_cross_display_capture_ids_refuse_before_input() {
    let (desk, driver) = monitor_desktop();
    let session = driver.session(crate::Policy::allow_all());
    let mut click = json!({"target":{"kind":"desktop","display_id":"left"},"x":1,"y":1});
    for id in ["", "missing", "asleep"] {
        let read = call(&session, "get_desktop_state", json!({"display_id":id})).await;
        assert_eq!(read.is_error, Some(true), "{read:?}");
        click["target"]["display_id"] = json!(id);
        let act = call(&session, "click", click.clone()).await;
        assert_eq!(act.is_error, Some(true), "{act:?}");
        assert!(act.structured_content.is_some(), "{act:?}");
    }
    let image = desktop_image(&session, json!({"display_id":"left"})).await;
    click["capture_id"] = image["capture_id"].clone();
    for id in ["primary", "above"] {
        click["target"]["display_id"] = json!(id);
        let r = call(&session, "click", click.clone()).await;
        assert_eq!(r.is_error, Some(true), "{r:?}");
        assert_eq!(
            r.structured_content.unwrap()["code"],
            "capture_target_mismatch"
        );
    }
    click["target"]["display_id"] = json!("left");
    assert!(steps(&desk).is_empty());
    let r = call(&session, "click", click.clone()).await;
    assert_ne!(r.is_error, Some(true), "{r:?}");
    assert_eq!(desk.0.acts.aimed.lock().unwrap().pop(), Some((-7., 1.)));
    assert_eq!(
        call(&session, "click", click.clone()).await.is_error,
        Some(true)
    );
    let image = desktop_image(&session, json!({"display_id":"left"})).await;
    for new_origin in [Some((-8, -1)), None] {
        {
            let mut d = desk.0.displays.lock().unwrap();
            let monitors = &mut d.monitors.as_mut().unwrap().outputs;
            if let Some(origin) = new_origin {
                monitors[1].frame_origin = Some(origin);
            } else {
                monitors.remove(1);
            }
        }
        click["capture_id"] = image["capture_id"].clone();
        for explicit in [true, false] {
            if !explicit {
                click.as_object_mut().unwrap().remove("capture_id");
            }
            let r = call(&session, "click", click.clone()).await;
            assert_eq!(r.is_error, Some(true), "{r:?}");
        }
        assert!(desk.0.acts.aimed.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_named_action_cannot_cross_an_output_boundary() {
    let (desk, driver) = monitor_desktop();
    let session = driver.session(crate::Policy::allow_all());
    let target = json!({"kind":"desktop","display_id":"left"});
    let img = desktop_image(
        &session,
        json!({"display_id":"left","max_image_dimension":4}),
    )
    .await;
    for mut args in [
        json!({"target":target,"x":4,"y":1}),
        json!({"target":target,"x":-1,"y":1}),
        json!({"target":target,"x":1,"y":2}),
        json!({"target":target,"path":[[0,0],[4,1],[2,1]],"steps":2}),
    ] {
        let tool = if args.get("path").is_some() {
            "drag"
        } else {
            "click"
        };
        for explicit in [false, true] {
            if explicit {
                args["capture_id"] = img["capture_id"].clone();
            }
            let r = call(&session, tool, args.clone()).await;
            assert_eq!(r.is_error, Some(true), "{r:?}");
        }
    }
    assert!(steps(&desk).is_empty());
    // None of the failed attempts may consume the capture.
    let ok = call(
        &session,
        "click",
        json!({"target":target,"x":3,"y":1,"capture_id":img["capture_id"]}),
    )
    .await;
    assert_ne!(ok.is_error, Some(true), "{ok:?}");
    assert_eq!(desk.0.acts.aimed.lock().unwrap().pop(), Some((-2., 2.)));
}

#[tokio::test]
async fn composite_and_named_output_land_at_the_same_global_point() {
    let (desk, driver) = monitor_desktop();
    let session = driver.session(crate::Policy::allow_all());
    {
        let mut report = desk.0.displays.lock().unwrap();
        report.width = 16;
        report.height = 8;
        let monitors = report.monitors.as_mut().unwrap();
        monitors.origin = (-8, -4);
        monitors.outputs[0].frame_origin = Some((8, 4));
        monitors.outputs[1].frame_origin = Some((0, 4));
        monitors.outputs[2].frame_origin = Some((8, 0));
    }
    let whole = desktop_image(&session, json!({})).await;
    let above = desktop_image(&session, json!({"display_id":"above"})).await;
    let pointer = desktop_image(&session, json!({"metadata_only":"pointer"})).await;
    let local = desktop_image(
        &session,
        json!({"metadata_only":"pointer","display_id":"above"}),
    )
    .await;
    assert_eq!(pointer, json!({"x":10,"y":2}));
    assert_eq!(local, json!({"x":2,"y":2}));
    assert_eq!(whole["frame_origin"], json!({"x":-8,"y":-4}));
    assert_eq!(above["frame_origin"], json!({"x":0,"y":-4}));
    for (image, x, y) in [(&whole, 5, 1), (&above, 2, 2)] {
        let mut args =
            json!({"target":{"kind":"desktop","display_id":image["display"]},"x":x,"y":y});
        for explicit in [false, true] {
            if explicit {
                args["capture_id"] = image["capture_id"].clone();
            }
            let result = call(&session, "hover", args.clone()).await;
            assert_ne!(result.is_error, Some(true), "{result:?}");
            assert_eq!(desk.0.acts.aimed.lock().unwrap().pop(), Some((2., -2.)));
        }
    }
}

#[tokio::test]
async fn crops_of_a_negative_origin_capture_stay_local_until_input() {
    let (desk, driver) = monitor_desktop();
    let session = driver.session(crate::Policy::allow_all());
    let left = desktop_image(
        &session,
        json!({"display_id":"left","max_image_dimension":4}),
    )
    .await;
    let mut crop = json!({"display_id":"above","capture_id":left["capture_id"],
        "region":{"x":1,"y":0,"width":2,"height":2}});
    assert_eq!(
        call(&session, "get_desktop_state", crop.clone())
            .await
            .is_error,
        Some(true)
    );
    crop["display_id"] = json!("left");
    let region = desktop_image(&session, crop).await;
    assert_eq!(region["screenshot_region"]["x"], 2.);
    assert_eq!(region["screenshot_width"], 4);
    let r = call(
        &session,
        "hover",
        json!({"target":{"kind":"desktop","display_id":"left"},
        "x":1,"y":2,"capture_id":region["capture_id"]}),
    )
    .await;
    assert_ne!(r.is_error, Some(true), "{r:?}");
    assert_eq!(desk.0.acts.aimed.lock().unwrap().pop(), Some((-5., 2.)));
}

#[tokio::test]
async fn nested_regions_compose_and_invalid_regions_never_publish() {
    let session = with_tools(&TestOs::default(), &[Operation::Window, Operation::Click])
        .session(crate::Policy::allow_all());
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
