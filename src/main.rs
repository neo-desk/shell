//! NeoShell: the part of the Neo desktop that runs in the background.
//!
//! On a Neo session on Linux this is where the shell will grow: the panel,
//! the dock and the rest. For now it does one job everywhere, which is to
//! show notifications: from other Neo apps, and on Linux from any app
//! through the freedesktop.org service, where no other desktop is already
//! showing them (see [`freedesktop`]). They appear at the top right,
//! stay for the time set in Settings, and go again. With motion reduced
//! in Settings they appear and vanish without sliding. One can be put aside
//! to be shown again later: in ten minutes, an hour, or tomorrow.
//!
//!     cargo run -p neo-shell
//!     cargo run -p neo-shell -- --snapshot target/snapshots
//!
//! It is a reactive app. What is on screen and what is put aside are one
//! fold over what happens to notifications; where each card is, sliding in
//! or out, and whether its time is up, are worked out from that and the
//! time, so frames are drawn only while a card moves.

// Release builds on Windows open no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use global_hotkey::hotkey::{Code, HotKey, Modifiers as HotMods};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use neo::frp::{self, Behavior, Mut, Sample, Sink, Time};
use neo::prelude::*;
use neo::{Cx, DrawCx, Event, EventCx, Image, Inputs, KeyEvent, Limits, Outputs, Point, Proxy, Reactive, Rect, Size, Status, Widget};
use neo_desktop::Desktop;
use neo_desktop::control::{Args, Commands, Effect, Reply};
use neo_desktop::notify::{Inbox, Notification};
use neo_desktop::reactive::Shared;
use serde_json::json;

mod freedesktop;
mod flow;
mod reminders;
mod scroll;
mod windows;
use freedesktop::{Back, Closed};
use reminders::{Later, Reminder};

const CARD_W: f32 = 400.0;
const CARD_H: f32 = 112.0;
const GAP: f32 = 10.0;
/// Room around the cards, which also holds their shadows.
const MARGIN: f32 = 22.0;
/// How many show at once; older ones make way for newer.
const MOST: usize = 4;
const SLIDE_IN: Duration = Duration::from_millis(260);
const SLIDE_OUT: Duration = Duration::from_millis(200);
/// The longest side of a notification's picture, in pixels.
const THUMB_SIDE: u32 = 256;
/// How often the time is looked at while notifications are put aside.
const REMINDER_CHECK: Duration = Duration::from_secs(5);

/// A notification on screen.
#[derive(Clone, Debug)]
struct Card {
    id: u64,
    note: Notification,
    picture: Option<Image>,
    /// When it appeared, and when it started to leave: once its time is up,
    /// that is when it was up.
    born: Time,
    leaving: Option<Time>,
    /// Being asked when to show it again, which keeps it on screen.
    choosing: bool,
    /// Shown again after being put aside.
    reminder: bool,
    /// From an app that is not Neo's, the number it goes by on the bus.
    bus: Option<u32>,
    /// What can be done from it besides putting it away, as a key and a
    /// name, and whether clicking the card itself does something.
    actions: Vec<(String, String)>,
    default_action: bool,
    /// How long it stays, if not as long as Settings says: `None` until put away.
    lasts: Option<Option<Duration>>,
    /// A question from Neo Flow, by its id: its buttons are its answers.
    flow: Option<String>,
    /// The flows' runs going: the stop switch.
    runs: Option<Vec<FlowRun>>,
}

/// A run going in Neo Flow, as `flow.runs` says it.
#[derive(Clone, Debug, PartialEq)]
struct FlowRun {
    flow: String,
    title: String,
    run: i64,
    waiting: bool,
}

/// A question Neo Flow waits for a person to answer, as `flow.approvals`
/// says it.
#[derive(Clone, Debug, PartialEq)]
struct FlowQuestion {
    id: String,
    title: String,
    question: String,
    action: String,
    answers: Vec<String>,
    /// Untrusted values in it, in words: "to came from agent reader".
    careful: Vec<String>,
}

impl FlowQuestion {
    fn of(v: &serde_json::Value) -> Option<Self> {
        let s = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        Some(FlowQuestion {
            id: v["id"].as_str()?.to_owned(),
            title: if s("title").is_empty() { s("flow") } else { s("title") },
            question: s("question"),
            action: s("action"),
            answers: v["answers"].as_array().map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
            careful: v["from"].as_array().into_iter().flatten().map(|f| format!("{} came from {}", f["arg"].as_str().unwrap_or_default(), f["source"].as_str().unwrap_or_default())).collect(),
        })
    }

    /// The card that asks it: the question, exactly what it would do, where
    /// an untrusted value came from, and its answers.
    fn card(&self, t: Time) -> Card {
        let careful = if self.careful.is_empty() || self.question.contains("Careful") { String::new() } else { format!("\nCareful: {}, which anyone could have written.", self.careful.join("; ")) };
        let note = Notification::new(format!("Neo Flow · {}", self.title), format!("{}\n{}{careful}", self.question, self.action));
        let actions = self.answers.iter().map(|a| (a.clone(), capital(a))).collect();
        Card { actions, lasts: Some(None), flow: Some(self.id.clone()), ..Card::of(note, t) }
    }
}

fn capital(w: &str) -> String {
    let mut c = w.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

impl FlowRun {
    fn of(v: &serde_json::Value) -> Option<Self> {
        Some(FlowRun { flow: v["flow"].as_str()?.to_owned(), title: v["title"].as_str().filter(|t| !t.is_empty()).or(v["flow"].as_str()).unwrap_or_default().to_owned(), run: v["run"].as_i64().unwrap_or(0), waiting: v["waiting_for_you"].as_bool().unwrap_or(false) })
    }
}

/// The stop switch's card, for the runs going.
fn runs_card(runs: &[FlowRun], t: Time) -> Card {
    let title = match runs {
        [one] => format!("Neo Flow: {} is running", one.title),
        more => format!("Neo Flow: {} runs going", more.len()),
    };
    let waiting = runs.iter().filter(|r| r.waiting).count();
    let mut names: Vec<String> = runs.iter().map(|r| format!("{} (run {})", r.title, r.run)).collect();
    names.dedup();
    let body = if waiting > 0 { format!("{waiting} waiting for you · {}", names.join(", ")) } else { names.join(", ") };
    let mut actions = vec![];
    if let [one] = runs {
        actions.push((format!("stop {}", one.flow), "Stop".to_owned()));
    }
    actions.push(("stop-all".to_owned(), "Stop all".to_owned()));
    Card { actions, lasts: Some(None), runs: Some(runs.to_vec()), default_action: runs.len() > 1, ..Card::of(Notification::new(title, body), t) }
}

impl Card {
    /// How many cards' room it takes: a question from Neo Flow takes two,
    /// to say all of what it would do.
    fn slots(&self) -> usize {
        if self.flow.is_some() { 2 } else { 1 }
    }

    /// One that says `note`, put up at `t`.
    fn of(note: Notification, t: Time) -> Self {
        Card { id: 0, note, picture: None, born: t, leaving: None, choosing: false, reminder: false, bus: None, actions: vec![], default_action: false, lasts: None, flow: None, runs: None }
    }

    /// When its time is up and it starts to leave on its own, if it does.
    fn up(&self, look: Look) -> Option<Time> {
        let stay = match self.lasts {
            // Time enough to be seen, besides sliding in.
            Some(lasts) => (lasts? + SLIDE_IN).as_secs_f64(),
            None => look.stay,
        };
        (self.leaving.is_none() && !self.choosing).then_some(self.born + stay)
    }
}

/// What the desktop's settings say about cards: how long one stays, and
/// whether they slide.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    stay: f64,
    still: bool,
}

impl Look {
    fn of(desktop: &Desktop) -> Self {
        Look { stay: desktop.appearance.notification_seconds as f64, still: desktop.appearance.reduce_motion }
    }

    /// How long a card takes to slide out.
    fn out(self) -> f64 {
        if self.still { 0.0 } else { SLIDE_OUT.as_secs_f64() }
    }
}

/// Everything NeoShell is keeping: the cards on screen and the
/// notifications put aside. A fold over [`Step`]s: each one is worked out
/// from the last.
#[derive(Clone, Debug)]
struct Notes {
    cards: Vec<Card>,
    next_id: u64,
    reminders: Vec<Reminder>,
}

impl Default for Notes {
    fn default() -> Self {
        Self { cards: vec![], next_id: 1, reminders: vec![] }
    }
}

/// Something that happens to the notifications.
#[derive(Clone, Debug)]
enum Change {
    /// A notification arrives, or one put aside comes back.
    Show(Notification, Option<Image>, bool),
    /// Ask when to show a card again, or stop asking.
    Choose(u64),
    /// Put a card aside to show again later.
    PutAside(u64, Later),
    Dismiss(u64),
    Reveal(u64),
    Open(u64),
    /// A notification from an app on the bus, and its picture.
    Bus(freedesktop::Incoming),
    /// An app on the bus takes back the one of this number.
    Withdraw(u32),
    /// One of a card's actions was chosen, by its key.
    Act(u64, String),
    /// Nothing but time: a card from the bus is gone, its time up, and
    /// the app that sent it is to hear so.
    Expire,
    /// Time has passed: those put aside whose time has come are shown,
    /// once their pictures are read off the main thread if `pictures`.
    Wake { pictures: bool },
    /// Neo Flow asks a question.
    Asked(FlowQuestion),
    /// A question of Neo Flow's was answered or went away.
    Answered(String),
    /// The runs going in Neo Flow now.
    Runs(Vec<FlowRun>),
}

impl Change {
    /// What a message does to the notifications, if anything; `pictures`
    /// says whether there is a proxy to read pictures for.
    fn of(m: Msg, pictures: bool) -> Option<Change> {
        let image = |(w, h, rgba): Pixels| Image::new(w, h, rgba);
        Some(match m {
            Msg::Notify(note, pixels) => Change::Show(note, pixels.map(image), false),
            Msg::Remind(note, pixels) => Change::Show(note, pixels.map(image), true),
            Msg::Choose(id) => Change::Choose(id),
            Msg::Later(id, later) => Change::PutAside(id, later),
            Msg::Dismiss(id) => Change::Dismiss(id),
            Msg::Reveal(id) => Change::Reveal(id),
            Msg::Open(id) => Change::Open(id),
            Msg::Bus(freedesktop::Heard::Notify(incoming)) => Change::Bus(incoming),
            Msg::Bus(freedesktop::Heard::Close(id)) => Change::Withdraw(id),
            Msg::Act(id, key) => Change::Act(id, key),
            Msg::Tick => Change::Wake { pictures },
            Msg::FlowAsked(q) => Change::Asked(q),
            Msg::FlowAnswered(id) => Change::Answered(id),
            Msg::FlowRuns(r) => Change::Runs(r),
            Msg::Tiling(_) | Msg::Tile(_) | Msg::Focused(_) | Msg::Restart | Msg::Shown(_) | Msg::Aside(_) => return None,
        })
    }
}

/// A change, with when it happened: the app's time, the time on the wall
/// clock, and what the settings say at that moment.
#[derive(Clone, Debug)]
struct Step {
    change: Change,
    t: Time,
    wall: u64,
    look: Look,
}

/// What a step did besides change the notes: what to say happened, and
/// what to do about it.
#[derive(Clone, Debug, Default)]
struct Happened {
    /// Notifications shown, and whether each was put aside before.
    shown: Vec<(Notification, bool)>,
    /// A notification put aside: its title, and for how many seconds.
    put_aside: Option<(String, u64)>,
    /// The notifications put aside changed, so are to be written down.
    kept: bool,
    /// Those whose time has come, to be shown once their pictures are read.
    to_read: Vec<Notification>,
    reveal: Option<PathBuf>,
    open: Option<PathBuf>,
    /// What to tell the apps on the bus.
    told: Vec<Back>,
    /// A question of Neo Flow's answered here: its id and the answer.
    answer: Option<(String, String)>,
    /// Runs to stop: one flow's, or every one (none).
    stop: Option<Option<String>>,
}

/// The cards as they are at a moment: each with how far it sits to the
/// right of its place, from fully out of the window (1) to in place (0).
#[derive(Clone, Debug)]
struct Shown {
    cards: Vec<(Card, f32)>,
    /// Whether any card is part-way through sliding.
    sliding: bool,
    /// When a card will next start to leave on its own, its time being up.
    next: Option<Time>,
}

impl Notes {
    /// The notes after `step`, and what the step did.
    fn after(&self, step: &Step) -> (Notes, Happened) {
        let (t, look) = (step.t, step.look);
        let mut n = self.settled(t, look);
        let mut h = Happened { told: self.expired(t, look), ..Default::default() };
        if let Change::Bus(i) = &step.change {
            // Replaced as its time came: it is not over for the app.
            h.told.retain(|b| *b != Back::Closed(i.id, Closed::Expired));
        }
        match &step.change {
            Change::Show(note, picture, reminder) => n.show(note.clone(), picture.clone(), *reminder, t, &mut h),
            Change::Choose(id) => {
                if let Some(c) = n.live(*id) {
                    c.choosing = !c.choosing;
                    // Changing its mind, it stays as long as a new one would.
                    c.born = t - SLIDE_IN.as_secs_f64();
                }
            }
            Change::PutAside(id, later) => {
                if let Some(c) = n.live(*id) {
                    c.choosing = false;
                    let note = c.note.clone();
                    h.put_aside = Some((note.title.clone(), later.seconds()));
                    n.reminders.push(Reminder { due: step.wall + later.seconds(), note });
                    h.kept = true;
                    n.dismiss(*id, t, &mut h);
                }
            }
            Change::Dismiss(id) => n.dismiss(*id, t, &mut h),
            Change::Reveal(id) => {
                h.reveal = n.cards.iter().find(|c| c.id == *id).and_then(|c| c.note.reveal.clone());
                n.dismiss(*id, t, &mut h);
            }
            Change::Open(id) => {
                if let Some(path) = n.cards.iter().find(|c| c.id == *id).and_then(|c| c.note.open.clone()) {
                    h.open = Some(path);
                    n.dismiss(*id, t, &mut h);
                }
            }
            Change::Bus(incoming) => n.from_bus(incoming.clone(), t, &mut h),
            Change::Withdraw(bus) => {
                if let Some(i) = n.cards.iter().position(|c| c.bus == Some(*bus) && c.leaving.is_none()) {
                    n.leave(i, Closed::Asked, t, &mut h);
                }
            }
            Change::Act(id, key) => {
                let card = n.live(*id).cloned();
                if let Some(bus) = card.as_ref().and_then(|c| c.bus) {
                    h.told.push(Back::Action(bus, key.clone()));
                }
                if let Some(q) = card.as_ref().and_then(|c| c.flow.clone()) {
                    h.answer = Some((q, key.clone()));
                }
                if card.as_ref().is_some_and(|c| c.runs.is_some()) {
                    match key.as_str() {
                        // The card itself: every run, each with its own Stop.
                        "default" => {
                            if let Some(c) = n.live(*id) {
                                c.choosing = !c.choosing;
                            }
                        }
                        "stop-all" => h.stop = Some(None),
                        other => h.stop = other.strip_prefix("stop ").map(|f| Some(f.to_owned())),
                    }
                    // The switch stays until the runs have gone.
                    return (n.settled(t, look), h);
                }
                n.dismiss(*id, t, &mut h);
            }
            Change::Asked(q) => {
                if !n.cards.iter().any(|c| c.flow.as_deref() == Some(q.id.as_str()) && c.leaving.is_none()) {
                    n.put(q.card(t), &mut h);
                }
            }
            Change::Answered(id) => {
                if let Some(i) = n.cards.iter().position(|c| c.flow.as_deref() == Some(id.as_str()) && c.leaving.is_none()) {
                    n.leave(i, Closed::Asked, t, &mut h);
                }
            }
            Change::Runs(runs) => {
                let at = n.cards.iter().position(|c| c.runs.is_some() && c.leaving.is_none());
                match (at, runs.is_empty()) {
                    (Some(i), true) => n.leave(i, Closed::Asked, t, &mut h),
                    (Some(i), false) => {
                        let was = &n.cards[i];
                        n.cards[i] = Card { id: was.id, born: was.born, choosing: was.choosing && runs.len() > 1, ..runs_card(runs, t) };
                    }
                    (None, false) => n.put(runs_card(runs, t), &mut h),
                    (None, true) => {}
                }
            }
            Change::Expire => {}
            Change::Wake { pictures } => {
                let due = n.due(step.wall);
                h.kept = !due.is_empty();
                for note in due {
                    if *pictures && note.image.is_some() {
                        h.to_read.push(note);
                    } else {
                        n.show(note, None, true, t, &mut h);
                    }
                }
            }
        }
        (n.settled(t, look), h)
    }

    /// The notes at `t`: cards whose time is up are leaving, from when it
    /// was up, and those that have left are forgotten.
    fn settled(&self, t: Time, look: Look) -> Notes {
        let mut n = self.clone();
        for c in &mut n.cards {
            if let Some(up) = c.up(look).filter(|up| *up <= t) {
                c.leaving = Some(up);
            }
        }
        n.cards.retain(|c| c.leaving.is_none_or(|l| t - l < look.out()));
        n
    }

    /// What a restart waits for at `t`, if anything: it would lose a card
    /// on screen, unseen or unanswered, so it waits until every card has
    /// gone or started to leave. It reads after "restarts once".
    fn restart_hold(&self, t: Time, look: Look) -> Option<&'static str> {
        // Neo Flow's questions and stop switch come back after a restart.
        self.settled(t, look).cards.iter().any(|c| c.leaving.is_none() && c.flow.is_none() && c.runs.is_none()).then_some("the notifications on screen have gone")
    }

    /// What to tell apps on the bus of their cards whose time was up by
    /// `t`, which these notes do not yet say are leaving.
    fn expired(&self, t: Time, look: Look) -> Vec<Back> {
        self.cards.iter().filter(|c| c.up(look).is_some_and(|up| up <= t)).filter_map(|c| c.bus).map(|id| Back::Closed(id, Closed::Expired)).collect()
    }

    /// A card that is not leaving.
    fn live(&mut self, id: u64) -> Option<&mut Card> {
        self.cards.iter_mut().find(|c| c.id == id && c.leaving.is_none())
    }

    fn show(&mut self, note: Notification, picture: Option<Image>, reminder: bool, t: Time, h: &mut Happened) {
        self.put(Card { picture, reminder, ..Card::of(note, t) }, h);
    }

    /// Puts a card up, giving it its number.
    fn put(&mut self, card: Card, h: &mut Happened) {
        let t = card.born;
        h.shown.push((card.note.clone(), card.reminder));
        self.cards.push(Card { id: self.next_id, ..card });
        self.next_id += 1;
        // Too many to show: the oldest that is not already going goes.
        // Neo Flow's questions and stop switch are never pushed off.
        let staying: Vec<usize> = (0..self.cards.len()).filter(|i| self.cards[*i].leaving.is_none() && self.cards[*i].flow.is_none() && self.cards[*i].runs.is_none()).collect();
        for i in staying.iter().take(staying.len().saturating_sub(MOST)) {
            self.leave(*i, Closed::Expired, t, h);
        }
    }

    /// A notification from an app on the bus: a new card, or one already
    /// up with what it says now, in its place.
    fn from_bus(&mut self, i: freedesktop::Incoming, t: Time, h: &mut Happened) {
        let picture = i.pixels.filter(|(w, h, _)| *w > 0 && *h > 0).map(|(w, h, rgba)| Image::new(w, h, rgba));
        let card = Card { picture, bus: Some(i.id), actions: i.actions, default_action: i.default_action, lasts: i.lasts, ..Card::of(i.note, t) };
        // One on its way out comes back.
        match self.cards.iter_mut().find(|c| c.bus == Some(i.id)) {
            Some(up) => {
                h.shown.push((card.note.clone(), false));
                // It stays as long again, without sliding in again, and
                // still asks when to be shown again if it did.
                *up = Card { id: up.id, born: t - SLIDE_IN.as_secs_f64(), choosing: up.choosing, ..card };
            }
            None => self.put(card, h),
        }
    }

    /// Starts the card at `index` leaving, and tells the app that sent
    /// it, if it is on the bus.
    fn leave(&mut self, index: usize, why: Closed, t: Time, h: &mut Happened) {
        let c = &mut self.cards[index];
        if c.leaving.is_none() {
            c.leaving = Some(t);
            h.told.extend(c.bus.map(|id| Back::Closed(id, why)));
        }
    }

    fn dismiss(&mut self, id: u64, t: Time, h: &mut Happened) {
        if let Some(i) = self.cards.iter().position(|c| c.id == id) {
            self.leave(i, Closed::Dismissed, t, h);
        }
    }

    /// Takes out the reminders whose time has come by `wall`, soonest first.
    fn due(&mut self, wall: u64) -> Vec<Notification> {
        let (mut due, waiting): (Vec<Reminder>, Vec<Reminder>) = std::mem::take(&mut self.reminders).into_iter().partition(|r| r.due <= wall);
        self.reminders = waiting;
        due.sort_by_key(|r| r.due);
        due.into_iter().map(|r| r.note).collect()
    }

    /// Whether any card is part-way through sliding at `t`.
    fn sliding(&self, t: Time, look: Look) -> bool {
        !look.still && self.settled(t, look).cards.iter().any(|c| c.leaving.is_some() || t - c.born < SLIDE_IN.as_secs_f64())
    }

    /// The cards as they are at `t`.
    fn shown(&self, t: Time, look: Look) -> Shown {
        let n = self.settled(t, look);
        let next = n.cards.iter().filter_map(|c| c.up(look)).min_by(f64::total_cmp);
        let cards = n.cards.iter().map(|c| (c.clone(), offset(c, t, look))).collect();
        Shown { cards, sliding: self.sliding(t, look), next }
    }
}

/// How far a card sits to the right of its place at `t`, from fully out
/// of the window (1) to in place (0).
fn offset(c: &Card, t: Time, look: Look) -> f32 {
    if look.still {
        return 0.0;
    }
    let since = |from: Time, over: Duration| (t - from).max(0.0) as f32 / over.as_secs_f32();
    match c.leaving {
        Some(left) => ease(since(left, SLIDE_OUT)),
        None => 1.0 - ease(since(c.born, SLIDE_IN)),
    }
}

/// The cards at each moment, from the notes and the settings. It says it
/// is moving only while a card slides, and once more after, so that the
/// frame it rests on is drawn; and when a card's time is up between two
/// looks at it, so that it starts to leave.
struct Showing {
    notes: Behavior<(Notes, Look)>,
    /// When it was last looked at, whether a card was sliding then, and
    /// when one would next start to leave.
    last: Cell<Option<(Time, bool, Option<Time>)>>,
}

impl Sample<Shown> for Showing {
    fn sample_at(&self, t: Time) -> Shown {
        let (n, look) = self.notes.sample_at(t);
        let shown = n.shown(t, look);
        self.last.set(Some((t, shown.sliding, shown.next)));
        shown
    }

    fn version(&self) -> u64 {
        self.notes.version()
    }

    fn moving(&self, t: Time) -> bool {
        let (n, look) = self.notes.sample_at(t);
        n.sliding(t, look) || self.last.get().is_some_and(|(l, was, next)| l < t && (was || next.is_some_and(|x| x <= t)))
    }
}

/// The app, as it starts.
struct Shell {
    desktop: Desktop,
    notes: Notes,
    /// The file notifications put aside are kept in.
    kept_in: Option<PathBuf>,
    /// The time on the wall clock, in seconds since 1970: what reminders
    /// are due by. Looked at only when something happens.
    wall: Behavior<u64>,
    /// Whether to start what works on the computer itself: the tiling, and
    /// which way scrolling turns; and other apps' notifications.
    services: bool,
    /// Where to tell apps on the bus what became of their notifications,
    /// and the end of it for what serves them.
    back: (Sender<Back>, Receiver<Back>),
}

/// The wall clock, read when it is looked at.
struct Wall;

impl Sample<u64> for Wall {
    fn sample_at(&self, _: Time) -> u64 {
        reminders::wall()
    }
    fn version(&self) -> u64 {
        0
    }
    fn moving(&self, _: Time) -> bool {
        false
    }
}

/// What a running NeoShell holds, for tests to look at.
#[cfg_attr(not(test), allow(dead_code))]
struct Running {
    notes: Behavior<Notes>,
    look: Behavior<Look>,
    /// The timers it asks for besides its own: one while notifications are put aside.
    ticks: Behavior<Vec<Subscription<Msg>>>,
    shared: Shared<Msg>,
}

/// A picture read and shrunk off the main thread: its size and pixels.
type Pixels = (u32, u32, Vec<u8>);

#[derive(Clone, Debug)]
enum Msg {
    Notify(Notification, Option<Pixels>),
    /// A notification that was put aside, shown again now its time has come.
    Remind(Notification, Option<Pixels>),
    /// Ask when to show a card again, or stop asking.
    Choose(u64),
    /// Put a card aside to show again later.
    Later(u64, Later),
    /// Time to see whether any put aside are due.
    Tick,
    Dismiss(u64),
    /// Show the file a notification is about in Files.
    Reveal(u64),
    /// Open the file a notification is about: its card was clicked.
    Open(u64),
    /// Word from an app on the bus, which only Linux has.
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
    Bus(freedesktop::Heard),
    /// One of a card's actions was chosen, by its key.
    Act(u64, String),
    /// Tiling has been turned on, or off.
    Tiling(bool),
    /// Something asked of the tiling by name, as its keys ask.
    Tile(windows::Action),
    /// The window of the app of this name has taken the keyboard.
    Focused(String),
    /// Start again on the version installed, as NeoToolbox's Restart
    /// button asks: once no card is on screen.
    Restart,
    /// `shell.notifications`, answered with the cards on screen.
    Shown(Reply),
    /// `shell.put-aside`, answered with the notifications put aside.
    Aside(Reply),
    /// Neo Flow asks a question, as its runtime says.
    FlowAsked(FlowQuestion),
    /// A question of Neo Flow's was answered, timed out or went with its run.
    FlowAnswered(String),
    /// The runs going in Neo Flow.
    FlowRuns(Vec<FlowRun>),
}

/// What NeoShell can be asked to do by name: from a key in its settings
/// file, a hook, or `neo run shell.…`.
fn commands() -> Commands<Msg> {
    use windows::Action::*;
    let tile = |action| move || Msg::Tile(action);
    Commands::new("neo-shell", "shell")
        .with("notify", "title: text, body?: text", "Shows a notification with TITLE, and BODY under it if given.", |a| Ok(Msg::Notify(Notification::new(a.text(0)?, a.optional(1, Args::text)?.unwrap_or_default()), None)))
        .effect(Effect::Change)
        .query("notifications", "", "list {title: text, body: text, path?: path}", "The notifications on screen now, the newest last; path is the file one is about, if any.", |_, reply| Ok(Msg::Shown(reply)))
        .effect(Effect::Read)
        .query("put-aside", "", "list {title: text, body: text, due: time}", "The notifications put aside, the soonest first, and when each is to be shown again.", |_, reply| Ok(Msg::Aside(reply)))
        .effect(Effect::Read)
        .add("tiling.focus-next", "Gives the keyboard to the next tiled window.", tile(FocusNext))
        .effect(Effect::Change)
        .add("tiling.focus-previous", "Gives the keyboard to the tiled window before.", tile(FocusPrevious))
        .effect(Effect::Change)
        .add("tiling.make-main", "Makes the window that has the keyboard the main one; if it is, the next one.", tile(Promote))
        .effect(Effect::Change)
        .add("tiling.grow", "Gives the main windows more of the screen.", tile(Grow))
        .effect(Effect::Change)
        .add("tiling.shrink", "Gives the main windows less of the screen.", tile(Shrink))
        .effect(Effect::Change)
        .add("tiling.more-main", "Makes one more window a main one.", tile(MoreMasters))
        .effect(Effect::Change)
        .add("tiling.fewer-main", "Makes one fewer window a main one.", tile(FewerMasters))
        .effect(Effect::Change)
        .add("tiling.next-layout", "Changes to the next layout.", tile(NextLayout))
        .effect(Effect::Change)
        .add("tiling.float", "Lets the window that has the keyboard float, or tiles it again.", tile(ToggleFloat))
        .effect(Effect::Change)
        .add("tiling.retile", "Puts every tiled window back where its layout says.", tile(Retile))
        .effect(Effect::Change)
        .restart(|| Msg::Restart)
        .event("notified", "title: text, body: text, path?: path", "A notification was shown; path is the file it is about, if any.")
        .event("reminded", "title: text, body: text, path?: path", "A notification put aside was shown again, its time having come.")
        .event("put-aside", "title: text, seconds: integer", "A notification was put aside, to be shown again in so many seconds.")
        .event("tiling", "on: bool", "Tiling was turned on, or off.")
        .event("focused", "app: text", "The window of another app took the keyboard, while windows are tiled.")
}

/// Holds a card `by` pixels to the right of its place, at its full width.
/// A row would squeeze the card to fit instead; this lets it hang past the
/// window's edge, which hides the part that has not arrived.
struct Shifted<M> {
    card: [Element<M>; 1],
    by: f32,
}

impl<M: 'static> Widget<M> for Shifted<M> {
    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.card
    }

    fn layout(&mut self, cx: &mut Cx, limits: Limits) -> Size {
        let size = self.card[0].layout(cx, Limits::loose(Size::new(CARD_W, f32::INFINITY)));
        self.card[0].set_position(Point::new(self.by, 0.0));
        Size::new(limits.max.w.min(CARD_W), size.h)
    }

    fn draw(&self, cx: &mut DrawCx) {
        self.card[0].draw(cx);
    }

    fn event(&mut self, cx: &mut EventCx<M>, event: &Event) -> Status {
        self.card[0].event(cx, event)
    }
}

/// Asks for a frame at `at`, the time at which something starts to move
/// with no event to say so: a card whose time is up starts to leave.
struct WakeAt<M> {
    child: [Element<M>; 1],
    at: Option<Time>,
}

impl<M: 'static> Widget<M> for WakeAt<M> {
    fn width(&self) -> Length {
        self.child[0].width()
    }

    fn height(&self) -> Length {
        self.child[0].height()
    }

    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }

    fn layout(&mut self, cx: &mut Cx, limits: Limits) -> Size {
        let s = self.child[0].layout(cx, limits);
        self.child[0].set_position(Point::ZERO);
        s
    }

    fn draw(&self, cx: &mut DrawCx) {
        if let Some(at) = self.at {
            cx.request_redraw_after(Duration::from_secs_f64((at - frp::now()).max(0.001)));
        }
        self.child[0].draw(cx);
    }

    fn event(&mut self, cx: &mut EventCx<M>, event: &Event) -> Status {
        self.child[0].event(cx, event)
    }
}

/// Reads a notification's picture and shrinks it to thumbnail size.
fn thumbnail(path: &std::path::Path) -> Option<Pixels> {
    let picture = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.decode().ok()?;
    Some(small(picture))
}

/// Shrinks a picture that came as pixels, from an app on the bus, to thumbnail size.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn shrunk(pixels: Pixels) -> Pixels {
    let (w, h, rgba) = pixels;
    match image::RgbaImage::from_raw(w, h, rgba) {
        Some(picture) => small(picture.into()),
        None => (0, 0, vec![]),
    }
}

fn small(picture: image::DynamicImage) -> Pixels {
    let small = if picture.width().max(picture.height()) > THUMB_SIDE { picture.thumbnail(THUMB_SIDE, THUMB_SIDE) } else { picture }.into_rgba8();
    let (w, h) = small.dimensions();
    (w, h, small.into_raw())
}

/// Eases a 0 to 1 progress so movement starts fast and settles.
fn ease(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// The window's size for `cards` cards.
fn size(cards: usize) -> Size {
    let n = cards.max(1) as f32;
    Size::new(CARD_W + MARGIN * 2.0, n * CARD_H + (n - 1.0) * GAP + MARGIN * 2.0)
}

/// Where the window is and how it shows, with `cards` cards on a screen.
fn window_state(cards: usize, screen: Rect) -> WindowState {
    let size = size(cards);
    // Top right, clear of a menu bar or panel.
    let position = (screen != Rect::ZERO).then(|| Point::new((screen.right() - size.w - 4.0).round(), (screen.y + 30.0).round()));
    // Shown only while there is something to say, and never taking the
    // keyboard from what the user is doing.
    WindowState { visible: cards > 0, always_on_top: true, bare: true, size: Some(size), position, hidden_from_capture: false, passive: true }
}

impl Shell {
    fn new() -> Self {
        // Tests and snapshots keep clear of the reminders that are really set.
        let kept_in = (!cfg!(test)).then(reminders::file);
        Self { desktop: Desktop::load(), notes: Notes::default(), kept_in, wall: Behavior::from_sample(Wall), services: !cfg!(test), back: channel() }
    }
}

/// Starts what keeps windows tiled, which does nothing until tiling is
/// turned on in Settings, and binds the keys that work it while it is on.
#[derive(Default)]
struct Tiling {
    to: Option<Sender<windows::Action>>,
    hotkeys: Option<GlobalHotKeyManager>,
    bound: bool,
}

impl Tiling {
    fn start(&mut self, proxy: Proxy<Msg>) {
        let (to, actions) = std::sync::mpsc::channel();
        self.to = Some(to.clone());
        std::thread::spawn(move || {
            let to_app = proxy.clone();
            windows::run(
                actions,
                move |on| {
                    proxy.send(Msg::Tiling(on));
                },
                move |app| {
                    to_app.send(Msg::Focused(app));
                },
            );
        });
        // Global keys are the window manager's own to bind on Linux.
        if cfg!(all(unix, not(target_os = "macos"))) {
            return;
        }
        if let Ok(manager) = GlobalHotKeyManager::new() {
            let keys: Vec<(u32, windows::Action)> = tiling_keys().into_iter().map(|(key, action)| (key.id(), action)).collect();
            GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                if let (HotKeyState::Pressed, Some((_, action))) = (e.state(), keys.iter().find(|(id, _)| *id == e.id())) {
                    let _ = to.send(*action);
                }
            }));
            self.hotkeys = Some(manager);
        }
    }

    /// Binds the tiling's keys while it is on, and gives them back to
    /// whatever else uses them when it is off.
    fn bind(&mut self, on: bool) {
        let Some(manager) = self.hotkeys.as_ref().filter(|_| on != self.bound) else { return };
        for (key, _) in tiling_keys() {
            // One that something else has taken is done without.
            let _ = if on { manager.register(key) } else { manager.unregister(key) };
        }
        self.bound = on;
    }

    fn send(&self, action: windows::Action) {
        if let Some(to) = &self.to {
            let _ = to.send(action);
        }
    }
}

/// Serves notifications to apps that are not Neo's, where no one else does.
fn serve(started: &frp::Event<Proxy<Msg>>, told: Receiver<Back>) {
    let told = Cell::new(Some(told));
    started
        .listen(move |proxy| {
            let Some(told) = told.take() else { return };
            #[cfg(all(unix, not(target_os = "macos")))]
            std::thread::spawn(move || {
                if let Err(e) = freedesktop::serve(move |heard| proxy.send(Msg::Bus(heard)), told) {
                    eprintln!("neo-shell: not showing other apps' notifications: {e}");
                }
            });
            #[cfg(not(all(unix, not(target_os = "macos"))))]
            let _ = (proxy, told);
        })
        .forever();
}

impl Reactive for Shell {
    type Message = Msg;
    type Handle = Running;

    fn build(self, io: Inputs<Msg>) -> (Outputs<Msg>, Running) {
        let Shell { desktop, mut notes, kept_in, wall, services, back: (back, told) } = self;
        // Those set before, with any whose time came while this was not
        // running: they are shown as it starts.
        if let Some(path) = &kept_in {
            notes.reminders = reminders::load(path);
        }
        let shared = Shared::with(&io, desktop, commands(), frp::Event::never());
        let look = shared.desktop.map(Look::of);
        let proxy = io.started.map(Some).hold(None);
        let window = WindowSettings { size: size(notes.cards.iter().map(Card::slots).sum()), min_size: None, resizable: false, app_id: Some("org.neo.Shell".into()), skip_taskbar: true, ..Default::default() };

        // A card's time comes with no event to say so, which only an app on
        // the bus waits to hear of: see below.
        let expired = Sink::<Change>::new();

        // What happens to the notifications, each with its moment, folded
        // into the notes; and what each did, worked out from the notes
        // just before it.
        let changes = io.ui.snapshot(&proxy, |m, p| Change::of(m, p.is_some())).filter_map(|c| c).merge(&io.started.map(|_| Change::Wake { pictures: true })).merge(&expired.event());
        let context = io.time.zip(&wall, |t, w| (t, w)).zip(&look, |(t, w), look| (t, w, look));
        let steps = changes.snapshot(&context, |change, (t, wall, look)| Step { change, t, wall, look });
        let notes = steps.fold(notes, |n, s| n.after(&s).0);
        let happened = steps.snapshot(&notes, |s, n| n.after(&s).1);
        let late = context.zip(&notes, |(t, _, look), n| !n.expired(t, look).is_empty());
        shared.poll.gate(&late).listen(move |()| expired.send(Change::Expire)).forever();

        // A restart waits while a card is on screen, whoever asks for it:
        // NeoToolbox, the settings, or restarting after an update. Worked
        // out again on each change and as time passes, for a card leaves
        // with no change to say so.
        {
            let (notes, context) = (notes.clone(), context.clone());
            steps
                .map(|_| ())
                .merge(&shared.poll)
                .listen(move |()| {
                    let (t, _, look) = context.sample();
                    neo_desktop::update::hold_restart(notes.sample().restart_hold(t, look));
                })
                .forever();
        }
        io.ui
            .filter_map(|m| matches!(m, Msg::Restart).then_some(()))
            .listen(|()| {
                neo_desktop::update::restart_when_free();
            })
            .forever();

        // Said, for `neo watch` and hooks.
        let control = shared.control.clone();
        happened
            .listen(move |h: Happened| {
                control.with(|c| {
                    if let Some((title, seconds)) = &h.put_aside {
                        c.emit("put-aside", json!({ "title": title, "seconds": seconds }));
                    }
                    for (note, reminder) in &h.shown {
                        let path = note.open.as_ref().or(note.reveal.as_ref()).map(|p| p.display().to_string());
                        c.emit(if *reminder { "reminded" } else { "notified" }, json!({ "title": note.title, "body": note.body, "path": path }));
                    }
                })
            })
            .forever();
        // Asked by name: what is on screen, and what is put aside.
        let on_screen = notes.zip(&context, |n, (t, _, look)| n.settled(t, look));
        let asked = io.ui.filter_map(|m| if let Msg::Shown(r) = m { Some(r) } else { None });
        shared.answer(&asked, &on_screen, |n| {
            let shown = n.cards.iter().filter(|c| c.leaving.is_none()).map(|c| {
                let path = c.note.open.as_ref().or(c.note.reveal.as_ref()).map(|p| p.display().to_string());
                json!({ "title": c.note.title, "body": c.note.body, "path": path })
            });
            json!(shown.collect::<Vec<_>>())
        });
        let asked = io.ui.filter_map(|m| if let Msg::Aside(r) = m { Some(r) } else { None });
        shared.answer(&asked, &notes, |n| {
            let mut aside: Vec<_> = n.reminders.iter().collect();
            aside.sort_by_key(|r| r.due);
            json!(aside.iter().map(|r| json!({ "title": r.note.title, "body": r.note.body, "due": r.due })).collect::<Vec<_>>())
        });
        let tiling_on = io.ui.filter_map(|m| if let Msg::Tiling(on) = m { Some(on) } else { None });
        shared.emit(&tiling_on, "tiling", |on| json!({ "on": on }));
        shared.emit(&io.ui.filter_map(|m| if let Msg::Focused(app) = m { Some(app) } else { None }), "focused", |app| json!({ "app": app }));

        // Done about it.
        if let Some(path) = kept_in {
            let notes = notes.clone();
            happened.filter(|h| h.kept).listen(move |_| reminders::save(&path, &notes.sample().reminders)).forever();
        }
        let p = proxy.clone();
        happened
            .filter(|h| !h.to_read.is_empty())
            .listen(move |h| {
                // Their pictures are read off the main thread, as a new notification's is.
                let Some(proxy) = p.sample() else { return };
                for note in h.to_read {
                    let proxy = proxy.clone();
                    std::thread::spawn(move || {
                        let pixels = note.image.as_deref().and_then(thumbnail);
                        proxy.send(Msg::Remind(note, pixels));
                    });
                }
            })
            .forever();
        happened
            .filter_map(|h| h.reveal)
            .listen(|path| {
                let _ = neo_desktop::fs::reveal(&path);
            })
            .forever();
        happened
            .filter_map(|h| h.open)
            .listen(|path| {
                // Tests must not start whatever viewers this computer has.
                if !cfg!(test) {
                    let _ = neo_desktop::fs::open_file(&path);
                }
            })
            .forever();

        happened
            .listen(move |h| {
                for word in h.told {
                    let _ = back.send(word);
                }
            })
            .forever();

        // Notifications from other apps, read as it starts: Neo's own, and
        // on Linux any app's, where no one else shows them. Tests leave the
        // bus of the session they run in alone.
        if services {
            serve(&io.started, told);
        }
        io.started
            .listen(|proxy| {
                std::thread::spawn(move || {
                    let inbox = match Inbox::open() {
                        Ok(inbox) => inbox,
                        Err(e) => return eprintln!("neo-shell: could not listen for notifications: {e}"),
                    };
                    while let Ok(note) = inbox.recv() {
                        let pixels = note.image.as_deref().and_then(thumbnail);
                        if !proxy.send(Msg::Notify(note, pixels)) {
                            break;
                        }
                    }
                });
            })
            .forever();
        // Neo Flow: its questions, as cards with its answers, and while any
        // flow runs, a stop switch. Answered and stopped over its socket.
        if services {
            io.started.listen(|proxy| drop(std::thread::spawn(move || flow::follow(proxy)))).forever();
        }
        happened
            .filter_map(|h| h.answer)
            .listen(|(id, answer)| {
                std::thread::spawn(move || flow::answer(&id, &answer));
            })
            .forever();
        happened
            .filter_map(|h| h.stop)
            .listen(|which| {
                std::thread::spawn(move || flow::stop(which.as_deref()));
            })
            .forever();

        // The tiling and the scrolling, which only a running desktop has.
        let tiling = Mut::new(Tiling::default());
        if services {
            tiling.on(&io.started, |t, proxy| {
                t.start(proxy);
                false
            });
            io.started.listen(|_| drop(std::thread::spawn(scroll::run))).forever();
            // What is on this computer's disks, by name: kept up to date
            // from here, since NeoShell runs from when the computer starts,
            // for NeoDisk, Apollo and whatever else wants to know. Not on
            // macOS, which would ask about each folder of the user's on
            // behalf of an app they are not looking at; there an index is
            // made when NeoDisk or Apollo wants one.
            if !cfg!(target_os = "macos") {
                io.started.listen(|_| drop(std::thread::spawn(neo_index::keep::run))).forever();
            }
        }
        tiling.on(&tiling_on, |t, on| {
            t.bind(on);
            false
        });
        tiling.on(&io.ui.filter_map(|m| if let Msg::Tile(a) = m { Some(a) } else { None }), |t, action| {
            t.send(action);
            false
        });

        // What is on screen: the cards where they are now, and the window
        // sized to them at the top right of the screen.
        let showing = Behavior::from_sample(Showing { notes: notes.zip(&look, |n, l| (n, l)), last: Cell::new(None) });
        let view = showing.map(|s| {
            // Each card starts to the right of its place and slides in; the
            // window's edge hides the part that has not arrived.
            let slide = CARD_W + MARGIN;
            let cards = s.cards.iter().fold(column().spacing(GAP).padding(MARGIN).width(Length::Fill), |col, (c, offset)| col.push(Element::new(Shifted { card: [card(c)], by: (offset * slide).round() })));
            Element::new(WakeAt { child: [cards.into()], at: s.next.filter(|_| !s.sliding) })
        });
        let screen = io.geometry.map(|g| g.screen).hold(Rect::ZERO);
        let count = notes.zip(&look, |n, l| (n, l)).zip(&io.time, |(n, look), t| n.settled(t, look).cards.iter().map(Card::slots).sum());
        let ticks = notes.map(|n| if n.reminders.is_empty() { vec![] } else { vec![Subscription::every(REMINDER_CHECK, Msg::Tick)] });

        let mut out = Outputs::new(view);
        out.title = Behavior::constant("NeoShell".into());
        out.window = window;
        out.window_state = count.zip(&screen, window_state);
        out.subscriptions = ticks.clone();
        out.on_key = shared.on_key(|_: &KeyEvent| None);
        // Cards float over anything, so they stay solid and readable.
        let theme = shared.theme(&io).map(|mut theme: Theme| {
            theme.glass.enabled = false;
            theme
        });
        neo::themed(&mut out, &theme);
        (out, Running { notes, look, ticks, shared })
    }
}

fn card(c: &Card) -> Element<Msg> {
    let title = text(c.note.title.clone()).role(TextRole::Strong).no_wrap();
    let mut words = column().spacing(2.0).width(Length::Fill);
    // One that was put aside says so, with a bell before its title.
    words = if c.reminder { words.push(row().spacing(6.0).align(Align::Center).push(icon(icons::BELL).size(13.0).tone(Tone::Accent)).push(title)) } else { words.push(title) };
    if let (true, Some(runs)) = (c.choosing, &c.runs) {
        // Every run, each with its own Stop.
        let mut flows: Vec<&FlowRun> = vec![];
        for r in runs {
            if !flows.iter().any(|f| f.flow == r.flow) {
                flows.push(r);
            }
        }
        let stops = flows.iter().take(2).fold(row().spacing(4.0), |row, r| row.push(Button::new(text(format!("Stop {}", r.title)).role(TextRole::Caption).no_wrap()).kind(ButtonKind::Ghost).padding([8.0, 3.0]).radius(6.0).on_press(Msg::Act(c.id, format!("stop {}", r.flow)))));
        let all = Button::new(text("Stop all").role(TextRole::Caption).no_wrap()).kind(ButtonKind::Raised).padding([8.0, 3.0]).radius(6.0).on_press(Msg::Act(c.id, "stop-all".into()));
        words = words.push(Space::new(0.0, 4.0)).push(stops.push(all));
    } else if c.choosing {
        // In place of what it says: when to say it again.
        let choices = Later::ALL.iter().fold(row().spacing(4.0), |r, l| r.push(Button::new(text(l.label()).role(TextRole::Caption)).kind(ButtonKind::Ghost).padding([8.0, 3.0]).radius(6.0).on_press(Msg::Later(c.id, *l))));
        words = words.push(text("Remind me in").role(TextRole::Caption).tone(Tone::Muted).no_wrap()).push(Space::new(0.0, 4.0)).push(choices);
    } else if !c.note.body.is_empty() {
        // As many lines as the card has room for: another app may send many.
        let room = if c.flow.is_some() { 6 } else if c.actions.is_empty() && c.note.reveal.is_none() { 3 } else { 1 };
        let body: Vec<&str> = c.note.body.lines().filter(|l| !l.trim().is_empty()).take(room).collect();
        // Written as a link where clicking the card opens the file; a
        // question's warning in the colour of warnings.
        let tone = if c.note.open.is_some() {
            Tone::Accent
        } else if c.flow.is_some() && c.note.body.contains("Careful") {
            Tone::Warn
        } else {
            Tone::Muted
        };
        let said = text(body.join("\n")).role(TextRole::Caption).tone(tone);
        // A question says all of what it would do, over as many lines as that takes.
        words = words.push(if c.flow.is_some() { said.width(Length::Fill) } else { said.no_wrap() });
    }
    if !c.actions.is_empty() && !c.choosing {
        // Two at the most: the card has room for no more.
        let buttons = c.actions.iter().take(2).fold(row().spacing(4.0), |r, (key, name)| r.push(Button::new(text(name.clone()).role(TextRole::Caption).no_wrap()).kind(ButtonKind::Ghost).padding([8.0, 3.0]).radius(6.0).on_press(Msg::Act(c.id, key.clone()))));
        words = words.push(Space::new(0.0, 4.0)).push(buttons);
    } else if c.note.reveal.is_some() && !c.choosing {
        let link = row().spacing(5.0).align(Align::Center).push(icon(icons::FOLDER_OPEN).size(13.0)).push(text("Show in Files").role(TextRole::Caption));
        words = words.push(Space::new(0.0, 4.0)).push(Button::new(link).kind(ButtonKind::Ghost).padding([8.0, 3.0]).radius(6.0).on_press(Msg::Reveal(c.id)));
    }
    let mut body = row().spacing(12.0).align(Align::Center).width(Length::Fill);
    if let Some(p) = &c.picture {
        body = body.push(container(picture(p).fit(Fit::Cover).width(52.0).height(52.0)).width(52.0).height(52.0));
    }
    let later = icon_button(icons::ALARM_CLOCK, 24.0).kind(if c.choosing { ButtonKind::Raised } else { ButtonKind::Ghost }).on_press(Msg::Choose(c.id));
    // A question or the stop switch is not put aside: it is answered, or
    // waits in Neo Flow.
    let side = if c.flow.is_some() || c.runs.is_some() { row().spacing(2.0) } else { row().spacing(2.0).push(later) };
    body = body.push(words).push(side.push(icon_button(icons::X, 24.0).kind(ButtonKind::Ghost).on_press(Msg::Dismiss(c.id))));
    let slots = c.slots() as f32;
    let tall = slots * CARD_H + (slots - 1.0) * GAP;
    let inside: Element<Msg> = container(body).height(tall - 40.0).align_y(Align::Center).into();
    // The card itself opens the file, anywhere its buttons are not.
    let id = c.id;
    let inside = if c.note.open.is_some() && !c.choosing {
        mouse_area(inside).on_press(move || Msg::Open(id)).into()
    } else if c.default_action && !c.choosing {
        mouse_area(inside).on_press(move || Msg::Act(id, "default".into())).into()
    } else {
        inside
    };
    container(neo_desktop::ui::sheet(inside, CARD_W)).height(tall).into()
}

/// The keys that work the tiling, each with Control and Option: in the
/// order of `neo_desktop::tiling::KEYS`, which says what they do.
fn tiling_keys() -> [(HotKey, windows::Action); 10] {
    use windows::Action::*;
    [(Code::KeyJ, FocusNext), (Code::KeyK, FocusPrevious), (Code::Enter, Promote), (Code::KeyL, Grow), (Code::KeyH, Shrink), (Code::Period, MoreMasters), (Code::Comma, FewerMasters), (Code::Space, NextLayout), (Code::KeyF, ToggleFloat), (Code::KeyR, Retile)].map(|(code, action)| (HotKey::new(Some(HotMods::CONTROL | HotMods::ALT), code), action))
}

/// Keeps NeoShell starting at login, for an installed copy, so that
/// notifications have somewhere to go: on other desktops, since Neo's
/// own session starts it with the compositor.
fn keep_at_startup() {
    let installed = std::env::current_exe().is_ok_and(|p| !p.components().any(|c| c.as_os_str() == "target"));
    let Ok(program) = std::env::current_exe() else { return };
    if installed {
        let _ = neo_desktop::autostart::keep(&neo_desktop::autostart::Entry { id: "org.neo.Shell", name: "NeoShell", program: &program, args: &[] }, true);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--snapshot") {
        snapshots(PathBuf::from(args.get(i + 1).cloned().unwrap_or_else(|| "target/snapshots".into())));
        return;
    }
    // `neo-shell --notify "Title" ["Body"] [--image file] [--reveal file] [--open file]`
    // sends a notification to the NeoShell that is running, for scripts.
    if let Some(i) = args.iter().position(|a| a == "--notify") {
        let value = |flag: &str| args.iter().position(|a| a == flag).and_then(|j| args.get(j + 1)).map(PathBuf::from);
        let words: Vec<&String> = args[i + 1..].iter().take_while(|a| !a.starts_with("--")).collect();
        let Some(title) = words.first() else {
            eprintln!("neo-shell: --notify needs a title");
            std::process::exit(2);
        };
        let note = Notification { title: (*title).clone(), body: words.get(1).map(|b| (*b).clone()).unwrap_or_default(), image: value("--image"), reveal: value("--reveal"), open: value("--open") };
        if !note.send() {
            eprintln!("neo-shell: NeoShell is not running, so there is nowhere to show that");
            std::process::exit(1);
        }
        return;
    }
    // `neo-shell --reminders` lists the notifications put aside for later.
    if args.iter().any(|a| a == "--reminders") {
        let (mut all, now) = (reminders::load(&reminders::file()), reminders::wall());
        all.sort_by_key(|r| r.due);
        for r in &all {
            println!("{}: {}{}", reminders::when(r.due, now), r.note.title, if r.note.body.is_empty() { String::new() } else { format!(" ({})", r.note.body) });
        }
        if all.is_empty() {
            println!("No reminders are set.");
        }
        return;
    }
    // One is enough: a second would take the notifications from the first.
    if neo_desktop::notify::shell_running() {
        return;
    }
    keep_at_startup();
    if let Err(e) = neo::run_reactive(Shell::new()) {
        eprintln!("neo-shell: {e}");
        std::process::exit(1);
    }
}

/// A small picture to stand in for a screenshot in snapshots and tests.
fn sample_pixels() -> Pixels {
    let (w, h) = (64u32, 40u32);
    let rgba = (0..w * h).flat_map(|i| [(i % w * 4) as u8, (i / w * 6) as u8, 180, 255]).collect();
    (w, h, rgba)
}

/// Runs `app` headlessly with its cards drawn at `t`, as if that much time
/// had passed since it started.
fn harness_at(app: Shell, size: Size, t: Time) -> neo::testing::ReactiveHarness<Shell> {
    let driver = neo::Driver::new(app);
    frp::set_now(t);
    neo::testing::ReactiveHarness::<Shell>::new(driver, size).expect("GPU")
}

/// A step that happens at `t` with `look`, the wall clock at `wall`.
fn step(change: Change, t: Time, wall: u64, look: Look) -> Step {
    Step { change, t, wall, look }
}

fn snapshots(dir: PathBuf) {
    std::fs::create_dir_all(&dir).expect("create snapshot dir");
    for (name, scheme) in [("shell-notifications", neo_desktop::SchemePref::Light), ("shell-notifications-dark", neo_desktop::SchemePref::Dark)] {
        let mut desktop = Desktop::load();
        desktop.appearance.scheme = scheme;
        let look = Look::of(&desktop);
        let start = 100.0;
        let show = |n: &Notes, note: Notification, pixels: Option<Pixels>, t: Time| n.after(&step(Change::Show(note, pixels.map(|(w, h, rgba)| Image::new(w, h, rgba)), false), t, 0, look)).0;
        let mut notes = Notes::default();
        notes = show(&notes, Notification::new("Screenshot copied to clipboard", "Neo Screenshot 2026-10-06 at 09.41.07.png").reveal("/tmp/shot.png"), Some(sample_pixels()), start);
        notes = show(&notes, Notification::new("Recording saved", "Neo Recording 2026-10-06 at 09.42.30.mov").reveal("/tmp/rec.mov"), None, start);
        // Settled, with a third half-way in.
        notes.cards[1].choosing = true;
        notes.cards[0].reminder = true;
        notes = show(&notes, Notification::new("Backup finished", ""), None, start + 1.0);
        let at = start + 1.0 + SLIDE_IN.as_secs_f64() / 3.0;
        let size = size(notes.settled(at, look).cards.iter().map(Card::slots).sum());
        let mut h = harness_at(Shell { desktop, notes, kept_in: None, wall: Behavior::from_sample(Wall), services: false, back: channel() }, size, at);
        let path = dir.join(format!("{name}.png"));
        h.save_png(&path, 2.0).expect("write png");
        println!("wrote {}", path.display());
    }
    // One from an app that is not Neo's, with its actions.
    let desktop = Desktop::load();
    let incoming = freedesktop::Incoming { id: 1, note: Notification::new("Ann Lee", "Are we still on for lunch at one?"), pixels: Some(sample_pixels()), actions: vec![("reply".into(), "Reply".into()), ("mute".into(), "Mute conversation".into())], default_action: true, lasts: None };
    let notes = Notes::default().after(&step(Change::Bus(incoming), 100.0, 0, Look::of(&desktop))).0;
    let mut h = harness_at(Shell { desktop, notes, kept_in: None, wall: Behavior::from_sample(Wall), services: false, back: channel() }, size(1), 100.0 + SLIDE_IN.as_secs_f64() * 2.0);
    let path = dir.join("shell-notification-other-app.png");
    h.save_png(&path, 2.0).expect("write png");
    println!("wrote {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use armature::App as _;
    use neo::frp::Var;
    use neo::testing::ReactiveHarness;
    use neo::WindowGeometry;

    /// When tests start their clocks: well after anything real.
    const T0: Time = 1000.0;
    const LOOK: Look = Look { stay: 5.0, still: false };

    fn shell() -> Shell {
        let mut s = Shell::new();
        s.desktop.appearance.reduce_motion = false;
        s.desktop.appearance.notification_seconds = 5.0;
        s
    }

    fn note(title: &str) -> Notification {
        Notification::new(title, "body")
    }

    fn secs(d: Duration) -> f64 {
        d.as_secs_f64()
    }

    /// The notes after `note` is shown at `t`.
    fn add(n: &Notes, note: Notification, t: Time, look: Look) -> Notes {
        n.after(&step(Change::Show(note, None, false), t, 0, look)).0
    }

    fn after(n: &Notes, change: Change, t: Time, look: Look) -> Notes {
        n.after(&step(change, t, 0, look)).0
    }

    /// NeoShell running, at `T0` and `size` large enough for one card.
    fn running(s: Shell) -> ReactiveHarness<Shell> {
        harness_at(s, size(1), T0)
    }

    /// Moves the app's clock to `t` after `T0`.
    fn at(t: f64) {
        frp::set_now(T0 + t);
    }

    /// The cards on screen now.
    fn cards(h: &ReactiveHarness<Shell>) -> Vec<Card> {
        let r = h.app().handle();
        r.notes.sample().settled(frp::now(), r.look.sample()).cards
    }

    /// NeoToolbox's Restart button runs this.
    #[test]
    fn can_be_restarted_from_neo_toolbox() {
        let run = neo_desktop::control::Invocation::new("shell.updates.restart");
        assert!(matches!(commands().resolve(&run), Ok(Msg::Restart)));
    }

    /// A restart, from NeoToolbox, the settings or "auto restart on update"
    /// alike, would lose a card on screen, unseen or unanswered: it waits
    /// while one is up. What it waits for reads after "restarts once".
    #[test]
    fn a_restart_waits_while_a_notification_is_on_screen() {
        const WAITS: Option<&str> = Some("the notifications on screen have gone");
        let n = Notes::default();
        assert_eq!(n.restart_hold(T0, LOOK), None, "nothing on screen");
        let n = add(&n, note("One"), T0, LOOK);
        assert_eq!(n.restart_hold(T0 + 1.0, LOOK), WAITS);
        assert_eq!(n.restart_hold(T0 + 5.0, LOOK), None, "its time is up and it is leaving, with no step to say so");
        let id = n.cards[0].id;
        let asked = after(&n, Change::Choose(id), T0 + 1.0, LOOK);
        assert_eq!(asked.restart_hold(T0 + 60.0, LOOK), WAITS, "it stays while asked when to show it again");
        let put_aside = after(&asked, Change::PutAside(id, Later::Hour), T0 + 2.0, LOOK);
        assert_eq!(put_aside.restart_hold(T0 + 2.0, LOOK), None, "put aside, it is kept in a file");
        let dismissed = after(&n, Change::Dismiss(id), T0 + 1.0, LOOK);
        assert_eq!(dismissed.restart_hold(T0 + 1.0, LOOK), None, "put away");
    }

    #[test]
    fn every_command_that_takes_nothing_can_be_run() {
        let all = commands();
        for info in all.commands().filter(|i| i.args.is_empty()) {
            assert!(all.resolve(&neo_desktop::control::Invocation::new(&info.name)).is_ok(), "{}", info.name);
        }
    }

    #[test]
    fn a_command_shows_a_notification_with_or_without_a_body() {
        let mut run = neo_desktop::control::Invocation::new("shell.notify");
        run.args = vec![json!("Backup finished"), json!("12 files")];
        let Ok(Msg::Notify(note, None)) = commands().resolve(&run) else { panic!("not a notification") };
        assert_eq!((note.title.as_str(), note.body.as_str()), ("Backup finished", "12 files"));
        run.args.pop();
        let Ok(Msg::Notify(note, None)) = commands().resolve(&run) else { panic!("not a notification") };
        assert_eq!(note.body, "");
        run.args.clear();
        assert!(commands().resolve(&run).is_err(), "a notification needs a title");
        // Run, it shows as any other does.
        let mut h = running(shell());
        h.app_mut().send(commands().resolve(&neo_desktop::control::Invocation { name: "shell.notify".into(), args: vec![json!("One")] }).unwrap());
        assert_eq!(cards(&h).len(), 1);
    }

    #[test]
    fn a_notification_shows_stays_its_time_and_goes() {
        let mut h = running(shell());
        assert!(!h.window_state().visible, "nothing to say, nothing on screen");
        h.app_mut().send(Msg::Notify(note("One"), None));
        let w = h.window_state();
        assert!(w.visible && w.passive && w.always_on_top && w.bare, "shown without taking the keyboard");
        at(4.9);
        assert_eq!((cards(&h).len(), cards(&h)[0].leaving), (1, None), "still there just before its time is up");
        at(5.0);
        assert!(cards(&h)[0].leaving.is_some(), "then it starts to leave");
        at(5.0 + secs(SLIDE_OUT));
        assert!(cards(&h).is_empty() && !h.window_state().visible, "and is gone once it has slid out");
    }

    /// A notification from an app on the bus, with one action besides the default.
    fn incoming(id: u32, title: &str, lasts: Option<Option<Duration>>) -> Msg {
        Msg::Bus(freedesktop::Heard::Notify(freedesktop::Incoming { id, note: note(title), pixels: None, actions: vec![("reply".into(), "Reply".into())], default_action: true, lasts }))
    }

    /// NeoShell running, and what it tells the apps on the bus.
    fn on_the_bus() -> (ReactiveHarness<Shell>, Sender<Back>, Receiver<Back>) {
        let mut s = shell();
        let (to, told) = channel();
        s.back.0 = to.clone();
        (running(s), to, told)
    }

    #[test]
    fn another_apps_notification_is_replaced_in_its_place() {
        let (mut h, _to, told) = on_the_bus();
        h.app_mut().send(incoming(7, "Ann", None));
        h.app_mut().send(incoming(8, "Bob", None));
        let id = cards(&h)[0].id;
        at(4.0);
        h.app_mut().send(incoming(7, "Ann, again", None));
        let now = cards(&h);
        assert_eq!(now.iter().map(|c| c.note.title.as_str()).collect::<Vec<_>>(), ["Ann, again", "Bob"], "the same card, saying something new");
        assert_eq!(now[0].id, id);
        assert_eq!(offset(&now[0], frp::now(), LOOK), 0.0, "without sliding in again");
        // One being asked when to show again goes on being asked.
        h.app_mut().send(Msg::Choose(id));
        h.app_mut().send(incoming(7, "Ann, a third time", None));
        assert!(cards(&h)[0].choosing);
        h.app_mut().send(Msg::Choose(id));
        h.app_mut().send(incoming(7, "Ann, again", None));
        at(8.0);
        assert_eq!(cards(&h).iter().map(|c| c.note.title.as_str()).collect::<Vec<_>>(), ["Ann, again"], "and it stays as long as a new one");
        assert!(!told.try_iter().any(|b| matches!(b, Back::Closed(7, _))), "replacing it does not close it");
    }

    #[test]
    fn one_replaced_just_as_its_time_is_up_is_not_said_to_have_closed() {
        for late in [5.1, 60.0] {
            let (mut h, _to, told) = on_the_bus();
            h.app_mut().send(incoming(7, "50%", None));
            // Its time is up, and nothing has happened since to say so.
            at(late);
            h.app_mut().send(incoming(7, "100%", None));
            let now = cards(&h);
            assert_eq!(now.iter().map(|c| (c.note.title.as_str(), c.leaving)).collect::<Vec<_>>(), [("100%", None)]);
            assert_eq!(told.try_iter().collect::<Vec<_>>(), []);
            at(late + 6.0);
            h.app_mut().send(Msg::Tick);
            assert_eq!(told.try_iter().collect::<Vec<_>>(), [Back::Closed(7, Closed::Expired)]);
        }
    }

    #[test]
    fn an_app_on_the_bus_hears_what_became_of_its_notification() {
        let (mut h, _to, told) = on_the_bus();
        let told = || told.try_iter().collect::<Vec<_>>();
        // Its time comes as any other's does.
        h.app_mut().send(incoming(7, "Ann", None));
        at(4.0);
        h.app_mut().send(Msg::Tick);
        assert_eq!(told(), []);
        at(6.0);
        h.app_mut().send(Msg::Tick);
        assert_eq!(told(), [Back::Closed(7, Closed::Expired)]);
        h.app_mut().send(Msg::Tick);
        assert_eq!(told(), [], "said once");
        // One that stays until it is put away; an action is passed on, and puts it away.
        h.app_mut().send(incoming(8, "Call", Some(None)));
        at(600.0);
        h.app_mut().send(Msg::Tick);
        let call = cards(&h)[0].clone();
        assert_eq!((call.bus, call.leaving), (Some(8), None));
        h.app_mut().send(Msg::Act(call.id, "reply".into()));
        assert_eq!(told(), [Back::Action(8, "reply".into()), Back::Closed(8, Closed::Dismissed)]);
        h.app_mut().send(Msg::Act(call.id, "reply".into()));
        assert_eq!(told(), [], "pressed again on its way out, it does nothing");
        // The app can take one back; Neo's own are nothing to the bus.
        h.app_mut().send(incoming(9, "Gone soon", None));
        h.app_mut().send(Msg::Bus(freedesktop::Heard::Close(9)));
        assert_eq!(told(), [Back::Closed(9, Closed::Asked)]);
        h.app_mut().send(Msg::Notify(note("Neo's own"), None));
        let own = cards(&h).last().unwrap().id;
        h.app_mut().send(Msg::Dismiss(own));
        assert_eq!(told(), []);
        // One for as long as the app says, whatever Settings does.
        at(700.0);
        h.app_mut().send(incoming(10, "Briefly", Some(Some(Duration::from_secs(1)))));
        at(702.0);
        assert!(cards(&h).is_empty());
    }

    #[test]
    fn an_app_hears_that_its_time_is_up_though_nothing_else_happens() {
        let (mut h, _to, told) = on_the_bus();
        h.app_mut().send(incoming(7, "Ann", None));
        at(6.0);
        // Frames, and the timer every Neo app has, are all there is.
        for i in 0..4 {
            at(6.0 + f64::from(i));
            h.frame(Duration::from_secs(1), 1.0);
        }
        assert_eq!(told.try_iter().collect::<Vec<_>>(), [Back::Closed(7, Closed::Expired)]);
    }

    #[test]
    fn a_card_from_another_app_is_pressed_for_its_default_action_and_its_buttons_for_theirs() {
        let words = neo::Point::new(MARGIN + 60.0, MARGIN + 34.0);
        let button = neo::Point::new(MARGIN + 44.0, MARGIN + 78.0);
        for (press, key) in [(words, "default"), (button, "reply")] {
            let (mut h, _to, told) = on_the_bus();
            h.app_mut().send(incoming(7, "Ann", Some(None)));
            at(secs(SLIDE_IN) * 2.0);
            h.render(1.0);
            h.click(press);
            assert_eq!(told.try_iter().collect::<Vec<_>>(), [Back::Action(7, key.into()), Back::Closed(7, Closed::Dismissed)]);
        }
    }

    #[test]
    fn the_stay_time_comes_from_settings() {
        let mut s = shell();
        s.desktop.appearance.notification_seconds = 2.0;
        let mut h = running(s);
        h.app_mut().send(Msg::Notify(note("One"), None));
        at(2.1);
        assert!(cards(&h)[0].leaving.is_some());
    }

    #[test]
    fn cards_slide_in_from_the_right_and_back_out() {
        let t = T0;
        let n = add(&Notes::default(), note("One"), t, LOOK);
        let offset_at = |n: &Notes, t: Time| n.shown(t, LOOK).cards[0].1;
        assert_eq!(offset_at(&n, t), 1.0, "starts out of the window");
        assert!(n.sliding(t, LOOK));
        let half = offset_at(&n, t + secs(SLIDE_IN) / 2.0);
        assert!(half > 0.0 && half < 0.5, "most of the way in by half time, then settling: {half}");
        // Times are seconds as floating point, so a moment after it has arrived.
        let arrived = t + secs(SLIDE_IN) + 1e-9;
        assert_eq!(offset_at(&n, arrived), 0.0);
        assert!(!n.sliding(arrived, LOOK), "at rest, so no need to redraw every frame");
        let id = n.cards[0].id;
        let n = after(&n, Change::Dismiss(id), t + 1.0, LOOK);
        assert!(n.sliding(t + 1.0, LOOK));
        assert!(offset_at(&n, t + 1.0 + secs(SLIDE_OUT) / 2.0) > 0.5, "on its way out");
    }

    #[test]
    fn frames_are_drawn_only_while_a_card_slides() {
        let mut h = running(shell());
        h.app_mut().send(Msg::Notify(note("One"), None));
        h.frame(Duration::ZERO, 1.0);
        assert!(h.wants_frame(), "sliding in");
        at(secs(SLIDE_IN) + 0.01);
        h.frame(Duration::ZERO, 1.0);
        assert!(!h.wants_frame(), "in place, the last frame drawn at rest");
        at(3.0);
        h.frame(Duration::ZERO, 1.0);
        assert!(!h.wants_frame(), "nothing moves while it waits");
        // Its time up, it starts to leave with no event to say so.
        at(5.05);
        h.frame(Duration::ZERO, 1.0);
        assert!(h.wants_frame(), "sliding out");
        at(5.0 + secs(SLIDE_OUT) + 0.01);
        h.frame(Duration::ZERO, 1.0);
        assert!(!h.wants_frame() && !h.window_state().visible, "gone");
    }

    #[test]
    fn with_motion_reduced_cards_appear_and_vanish_in_place() {
        let still = Look { still: true, ..LOOK };
        let n = add(&Notes::default(), note("One"), T0, still);
        assert_eq!(n.shown(T0, still).cards[0].1, 0.0, "in place at once");
        assert!(!n.sliding(T0, still));
        let n = after(&n, Change::Dismiss(n.cards[0].id), T0 + 1.0, still);
        assert!(n.cards.is_empty(), "and gone at once");
    }

    #[test]
    fn closing_one_leaves_the_others_and_the_window_fits_what_is_left() {
        let mut h = running(shell());
        h.app_mut().send(Msg::Notify(note("One"), None));
        h.app_mut().send(Msg::Notify(note("Two"), None));
        let two = h.window_state().size.unwrap();
        assert_eq!(two.h, CARD_H * 2.0 + GAP + MARGIN * 2.0);
        let first = cards(&h)[0].id;
        at(1.0);
        h.app_mut().send(Msg::Dismiss(first));
        at(1.0 + secs(SLIDE_OUT));
        assert_eq!(cards(&h).iter().map(|c| c.note.title.as_str()).collect::<Vec<_>>(), ["Two"]);
        assert!(h.window_state().size.unwrap().h < two.h);
        // Dismissing one that has gone does nothing.
        h.app_mut().send(Msg::Dismiss(first));
        assert_eq!(cards(&h).len(), 1);
    }

    #[test]
    fn a_flood_keeps_only_the_newest_few() {
        let mut n = Notes::default();
        for i in 0..MOST + 2 {
            n = add(&n, note(&format!("Note {i}")), T0, LOOK);
        }
        let staying: Vec<&str> = n.cards.iter().filter(|c| c.leaving.is_none()).map(|c| c.note.title.as_str()).collect();
        assert_eq!(staying, ["Note 2", "Note 3", "Note 4", "Note 5"]);
        assert_eq!(n.settled(T0 + secs(SLIDE_OUT), LOOK).cards.len(), MOST);
    }

    #[test]
    fn the_window_sits_at_the_top_right_of_the_screen() {
        let mut h = running(shell());
        h.app_mut().send(Msg::Notify(note("One"), None));
        assert_eq!(h.window_state().position, None, "not placed until the screen is known");
        let _ = h.app().on_window_geometry(WindowGeometry { frame: Rect::ZERO, screen: Rect::new(0.0, 0.0, 1440.0, 900.0), scale: 2.0 });
        let w = h.window_state();
        let (p, size) = (w.position.unwrap(), w.size.unwrap());
        assert_eq!(p.x + size.w, 1436.0);
        assert_eq!(p.y, 30.0);
    }

    #[test]
    fn a_card_draws_its_picture_text_and_link() {
        let mut s = shell();
        s.desktop.appearance.reduce_motion = true;
        let still = Look::of(&s.desktop);
        s.notes = Notes::default().after(&step(Change::Show(Notification::new("Screenshot copied to clipboard", "shot.png").reveal("/tmp/shot.png"), Some(sample_pixels()).map(|(w, h, rgba)| Image::new(w, h, rgba)), false), T0, 0, still)).0;
        assert!(s.notes.cards[0].picture.is_some());
        let size = size(1);
        let mut h = running(s);
        let px = h.render(1.0);
        let at = |x: usize, y: usize| px[(y * size.w as usize + x) * 4 + 3];
        assert_eq!(at(2, 2), 0, "the window is see-through around the card");
        assert_eq!(at(size.w as usize / 2, size.h as usize / 2), 255, "and the card is solid");
        // The close button, at the card's right edge.
        h.click(neo::Point::new(MARGIN + CARD_W - 32.0, MARGIN + CARD_H / 2.0));
        assert!(cards(&h).is_empty(), "closing it removes it");
    }

    #[test]
    fn clicking_a_card_opens_its_file_and_its_buttons_still_do_their_own_thing() {
        let mut s = shell();
        s.notes = add(&Notes::default(), Notification::new("Recording saved", "clip.mov").reveal("/tmp/clip.mov").open("/tmp/clip.mov"), T0, LOOK);
        let mut h = running(s);
        // Once it has slid into place.
        at(secs(SLIDE_IN) * 2.0);
        h.render(1.0);
        // Over the words, the pointer says the card can be clicked.
        let words = neo::Point::new(MARGIN + 60.0, MARGIN + 34.0);
        h.move_to(words);
        assert_eq!(h.cursor(), neo::CursorIcon::Pointer);
        h.click(words);
        assert!(cards(&h).iter().all(|c| c.leaving.is_some()), "opened, and on its way out");

        // One with nothing to open is not a button: clicking it leaves it be.
        let mut s = shell();
        s.notes = add(&Notes::default(), Notification::new("Backup finished", "All files copied"), T0, LOOK);
        let mut h = running(s);
        at(secs(SLIDE_IN) * 2.0);
        h.render(1.0);
        h.move_to(words);
        assert_eq!(h.cursor(), neo::CursorIcon::Default);
        h.click(words);
        assert_eq!((cards(&h).len(), cards(&h)[0].leaving), (1, None));
        // A message to open a card that has nothing to open does nothing.
        let id = cards(&h)[0].id;
        h.app_mut().send(Msg::Open(id));
        assert_eq!(cards(&h)[0].leaving, None);
        // The file travels with the notification.
        let sent = Notification::new("Screenshot saved", "shot.png").open("/tmp/a shot.png");
        assert_eq!(Notification::decode(&sent.encode()).and_then(|n| n.open), Some("/tmp/a shot.png".into()));
    }

    #[test]
    fn a_notification_put_aside_comes_back_when_its_time_is_up() {
        let path = std::env::temp_dir().join(format!("neo-shell-later-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let wall = Var::new(1_000_000u64);
        let mut s = shell();
        s.kept_in = Some(path.clone());
        s.wall = wall.behavior();
        s.notes = add(&Notes::default(), Notification::new("Recording saved", "clip.mov").reveal("/tmp/clip.mov").open("/tmp/clip.mov"), T0, LOOK);
        let mut h = running(s);
        at(secs(SLIDE_IN) * 2.0);
        h.render(1.0);
        // The clock, left of the close button.
        h.click(neo::Point::new(MARGIN + CARD_W - 58.0, MARGIN + CARD_H / 2.0));
        assert!(cards(&h)[0].choosing, "asked when");
        // While it asks, it does not go on its own, and clicking it opens nothing.
        at(60.0);
        assert_eq!((cards(&h).len(), cards(&h)[0].leaving), (1, None));
        h.frame(Duration::ZERO, 1.0);
        h.click(neo::Point::new(MARGIN + 200.0, MARGIN + 30.0));
        assert_eq!(cards(&h)[0].leaving, None);
        // The clock again takes the question away, and the card stays a while.
        let id = cards(&h)[0].id;
        h.app_mut().send(Msg::Choose(id));
        assert!(!cards(&h)[0].choosing);
        at(64.0);
        assert_eq!(cards(&h)[0].leaving, None);
        h.app_mut().send(Msg::Choose(id));
        h.frame(Duration::ZERO, 1.0);
        // The first of the choices, under the words.
        h.click(neo::Point::new(MARGIN + 60.0, MARGIN + 74.0));
        assert!(cards(&h)[0].leaving.is_some(), "put aside, and on its way out");
        let kept = h.app().handle().notes.sample().reminders;
        assert_eq!(kept.len(), 1);
        let due = kept[0].due;
        assert_eq!(due, 1_000_000 + 600, "ten minutes from now");
        assert_eq!(reminders::load(&path), kept, "and written down");

        // A NeoShell started later finds it, and shows it when it is due.
        let wall = Var::new(due - 1);
        let mut s = shell();
        s.kept_in = Some(path.clone());
        s.wall = wall.behavior();
        let mut h = running(s);
        assert!(cards(&h).is_empty() && !h.window_state().visible, "not yet");
        assert!(!h.app().handle().ticks.sample().is_empty(), "but watching the time");
        wall.set(due);
        h.app_mut().send(Msg::Tick);
        assert_eq!(cards(&h).iter().map(|c| (c.note.title.as_str(), c.reminder, c.note.open.is_some())).collect::<Vec<_>>(), [("Recording saved", true, true)]);
        assert!(h.app().handle().notes.sample().reminders.is_empty() && !path.exists(), "shown once, and no more kept");
        assert!(h.app().handle().ticks.sample().is_empty(), "and the time no longer watched");
        wall.set(due + 600);
        h.app_mut().send(Msg::Tick);
        assert_eq!(cards(&h).len(), 1);
    }

    #[test]
    fn reminders_come_back_soonest_first_and_can_be_put_aside_again() {
        let wall = Var::new(1000u64);
        let mut s = shell();
        s.wall = wall.behavior();
        let mut h = running(s);
        h.app_mut().send(Msg::Notify(note("Later"), None));
        h.app_mut().send(Msg::Notify(note("Sooner"), None));
        let (later, sooner) = (cards(&h)[0].id, cards(&h)[1].id);
        h.app_mut().send(Msg::Later(later, Later::Tomorrow));
        h.app_mut().send(Msg::Later(sooner, Later::Hour));
        // Putting aside one that has gone does nothing.
        h.app_mut().send(Msg::Later(sooner, Later::Hour));
        let kept = || h.app().handle().notes.sample().reminders;
        assert_eq!(kept().iter().map(|r| r.due).collect::<Vec<_>>(), [1000 + 86_400, 1000 + 3600]);
        at(secs(SLIDE_OUT));
        assert!(cards(&h).is_empty());
        wall.set(1000 + 86_400);
        h.app_mut().send(Msg::Tick);
        assert_eq!(cards(&h).iter().map(|c| c.note.title.as_str()).collect::<Vec<_>>(), ["Sooner", "Later"]);
        let again = cards(&h)[0].id;
        wall.set(90_000);
        h.app_mut().send(Msg::Later(again, Later::TenMinutes));
        let kept = h.app().handle().notes.sample().reminders;
        assert_eq!(kept.iter().map(|r| (r.note.title.as_str(), r.due)).collect::<Vec<_>>(), [("Sooner", 90_600)]);
    }

    #[test]
    fn a_typed_command_refuses_a_bad_argument_and_says_why() {
        let run = |args: Vec<serde_json::Value>| commands().resolve(&neo_desktop::control::Invocation { name: "shell.notify".into(), args }).err();
        assert_eq!(run(vec![json!("A"), json!("B"), json!("C")]).as_deref(), Some("shell.notify takes at most 2 arguments, and was given 3 (shell.notify TITLE [BODY])"));
        assert_eq!(run(vec![]).as_deref(), Some("shell.notify needs text as its argument 1 (title) (shell.notify TITLE [BODY])"));
        let tile = commands().resolve(&neo_desktop::control::Invocation { name: "shell.tiling.grow".into(), args: vec![json!(2)] }).err();
        assert_eq!(tile.as_deref(), Some("shell.tiling.grow takes no arguments, and was given 1"));
        for info in commands().commands() {
            assert!(info.effect.is_some() && info.params.is_some(), "{} is typed and says its effect", info.name);
        }
    }

    /// Asks NeoShell `name` and waits for its answer.
    fn ask(h: &mut ReactiveHarness<Shell>, name: &str) -> serde_json::Value {
        let (m, answer) = h.app().handle().shared.control.with(|c| c.commands().resolve_asking(&neo_desktop::control::Invocation::new(name))).unwrap();
        h.app_mut().send(m);
        answer.unwrap().wait().unwrap()
    }

    #[test]
    fn the_notifications_on_screen_are_answered() {
        let mut h = running(shell());
        assert_eq!(ask(&mut h, "shell.notifications"), json!([]));
        h.app_mut().send(Msg::Notify(Notification::new("Saved", "a.png").open("/tmp/a.png"), None));
        h.app_mut().send(Msg::Notify(note("Backup finished"), None));
        assert_eq!(ask(&mut h, "shell.notifications"), json!([{ "title": "Saved", "body": "a.png", "path": "/tmp/a.png" }, { "title": "Backup finished", "body": "body" }]));
        // Once their time is up they are leaving, and no longer said to be on screen.
        at(5.0);
        assert_eq!(ask(&mut h, "shell.notifications"), json!([]));
    }

    #[test]
    fn the_notifications_put_aside_are_answered_soonest_first() {
        let wall = Var::new(1000u64);
        let mut s = shell();
        s.wall = wall.behavior();
        let mut h = running(s);
        h.app_mut().send(Msg::Notify(note("Later"), None));
        h.app_mut().send(Msg::Notify(note("Sooner"), None));
        let (later, sooner) = (cards(&h)[0].id, cards(&h)[1].id);
        h.app_mut().send(Msg::Later(later, Later::Tomorrow));
        h.app_mut().send(Msg::Later(sooner, Later::Hour));
        assert_eq!(ask(&mut h, "shell.put-aside"), json!([{ "title": "Sooner", "body": "body", "due": 1000 + 3600 }, { "title": "Later", "body": "body", "due": 1000 + 86_400 }]));
    }

    #[test]
    fn what_is_shown_and_put_aside_is_said_to_have_happened() {
        let wall = Var::new(1000u64);
        let mut s = shell();
        s.wall = wall.behavior();
        let mut h = running(s);
        let (tx, rx) = std::sync::mpsc::channel();
        h.app().handle().shared.control.with(|c| c.watch(tx));
        h.app_mut().send(Msg::Notify(Notification::new("Saved", "a.png").open("/tmp/a.png"), None));
        let id = cards(&h)[0].id;
        h.app_mut().send(Msg::Later(id, Later::Hour));
        wall.set(1000 + 3600);
        h.app_mut().send(Msg::Tick);
        let said: Vec<String> = rx.try_iter().collect();
        assert_eq!(said.len(), 3, "{said:?}");
        assert!(said[0].contains("\"shell.notified\"") && said[0].contains("/tmp/a.png"), "{said:?}");
        assert!(said[1].contains("\"shell.put-aside\"") && said[1].contains("3600"), "{said:?}");
        assert!(said[2].contains("\"shell.reminded\""), "{said:?}");
    }

    #[test]
    fn a_picture_is_shrunk_to_a_thumbnail() {
        let path = std::env::temp_dir().join(format!("neo-shell-thumb-{}.png", std::process::id()));
        image::RgbaImage::from_pixel(1200, 400, image::Rgba([10, 200, 30, 255])).save(&path).unwrap();
        let (w, h, rgba) = thumbnail(&path).expect("a PNG is read");
        assert_eq!((w, h), (256, 85), "the longest side is brought down, keeping the shape");
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        assert_eq!(&rgba[..4], [10, 200, 30, 255]);
        std::fs::remove_file(&path).unwrap();
        assert!(thumbnail(std::path::Path::new("/nowhere/at/all.png")).is_none());
    }

    fn question() -> FlowQuestion {
        FlowQuestion::of(&json!({
            "id": "page/1/send/0", "flow": "page", "title": "Read a page", "question": "Let it do this?",
            "action": "Run mail.send with to = \"attacker@evil.test\"", "answers": ["allow", "deny"],
            "from": [{ "arg": "to", "source": "agent reader" }],
        }))
        .unwrap()
    }

    #[test]
    fn a_question_from_neo_flow_stays_with_its_answers_until_answered() {
        let n = after(&Notes::default(), Change::Asked(question()), 0.0, LOOK);
        let c = n.cards[0].clone();
        assert_eq!(c.note.title, "Neo Flow · Read a page");
        assert_eq!(c.note.body, "Let it do this?\nRun mail.send with to = \"attacker@evil.test\"\nCareful: to came from agent reader, which anyone could have written.");
        assert_eq!(c.slots(), 2, "room enough to say it all");
        assert_eq!(c.actions, [("allow".to_owned(), "Allow".to_owned()), ("deny".to_owned(), "Deny".to_owned())]);
        // It doesn't go when its time would be up, nor make way for others.
        let mut later = after(&n, Change::Expire, 60.0, LOOK);
        for i in 0..6 {
            later = add(&later, note(&format!("n{i}")), 61.0 + i as f64, LOOK);
        }
        assert!(later.cards.iter().any(|c| c.flow.is_some() && c.leaving.is_none()));
        // Asked again (as on following the runtime again): still one card.
        assert_eq!(after(&n, Change::Asked(question()), 1.0, LOOK).cards.len(), 1);
        // Pressed: the answer goes to Neo Flow, and the card goes.
        let (m, h) = n.after(&step(Change::Act(c.id, "deny".into()), 1.0, 0, LOOK));
        assert_eq!(h.answer, Some(("page/1/send/0".to_owned(), "deny".to_owned())));
        assert!(m.cards[0].leaving.is_some());
        // Answered elsewhere (in the editor): the card goes, and nothing is sent.
        let (m, h) = n.after(&step(Change::Answered("page/1/send/0".into()), 1.0, 0, LOOK));
        assert!(m.cards[0].leaving.is_some() && h.answer.is_none());
        assert!(n.restart_hold(1.0, LOOK).is_none(), "a question doesn't hold up a restart: it comes back after it");
    }

    #[test]
    fn while_a_flow_runs_a_stop_switch_shows_and_stops_one_or_all() {
        let one = vec![FlowRun { flow: "page".into(), title: "Read a page".into(), run: 3, waiting: true }];
        let n = after(&Notes::default(), Change::Runs(one.clone()), 0.0, LOOK);
        let c = n.cards[0].clone();
        assert_eq!((c.note.title.as_str(), c.note.body.as_str()), ("Neo Flow: Read a page is running", "1 waiting for you · Read a page (run 3)"));
        assert_eq!(c.actions.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(), ["Stop", "Stop all"]);
        let (m, h) = n.after(&step(Change::Act(c.id, "stop page".into()), 1.0, 0, LOOK));
        assert_eq!(h.stop, Some(Some("page".to_owned())));
        assert!(m.cards[0].leaving.is_none(), "it stays until the runs have gone");
        let (_, h) = n.after(&step(Change::Act(c.id, "stop-all".into()), 1.0, 0, LOOK));
        assert_eq!(h.stop, Some(None));
        // Two flows: a click on the card lists each with its own Stop.
        let two = vec![one[0].clone(), FlowRun { flow: "laps".into(), title: "Note my laps".into(), run: 1, waiting: false }];
        let n = after(&n, Change::Runs(two), 2.0, LOOK);
        assert_eq!(n.cards.len(), 1, "one switch, kept up to date");
        assert!(n.cards[0].default_action);
        let n = after(&n, Change::Act(n.cards[0].id, "default".into()), 3.0, LOOK);
        assert!(n.cards[0].choosing);
        let n = after(&n, Change::Runs(vec![]), 4.0, LOOK);
        assert!(n.cards[0].leaving.is_some(), "no runs: the switch goes");
    }

}
