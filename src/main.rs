//! NeoShell: the part of the Neo desktop that runs in the background.
//!
//! On a Neo session on Linux this is where the shell will grow: the panel,
//! the dock and the rest. For now it does one job everywhere, which is to
//! show notifications from other Neo apps. They appear at the top right,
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
use std::sync::mpsc::Sender;
use std::time::Duration;

use global_hotkey::hotkey::{Code, HotKey, Modifiers as HotMods};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use neo::frp::{self, Behavior, Mut, Sample, Time};
use neo::prelude::*;
use neo::{Cx, DrawCx, Event, EventCx, Image, Inputs, KeyEvent, Limits, Outputs, Point, Proxy, Reactive, Rect, Size, Status, Widget};
use neo_desktop::Desktop;
use neo_desktop::control::{Args, Commands};
use neo_desktop::notify::{Inbox, Notification};
use neo_desktop::reactive::Shared;
use serde_json::json;

mod reminders;
mod scroll;
mod windows;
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
    /// Time has passed: those put aside whose time has come are shown,
    /// once their pictures are read off the main thread if `pictures`.
    Wake { pictures: bool },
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
            Msg::Tick => Change::Wake { pictures },
            Msg::Tiling(_) | Msg::Tile(_) | Msg::Focused(_) => return None,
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
        let mut h = Happened::default();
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
                    n.dismiss(*id, t);
                }
            }
            Change::Dismiss(id) => n.dismiss(*id, t),
            Change::Reveal(id) => {
                h.reveal = n.cards.iter().find(|c| c.id == *id).and_then(|c| c.note.reveal.clone());
                n.dismiss(*id, t);
            }
            Change::Open(id) => {
                if let Some(path) = n.cards.iter().find(|c| c.id == *id).and_then(|c| c.note.open.clone()) {
                    h.open = Some(path);
                    n.dismiss(*id, t);
                }
            }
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
            if c.leaving.is_none() && !c.choosing && t - c.born >= look.stay {
                c.leaving = Some(c.born + look.stay);
            }
        }
        n.cards.retain(|c| c.leaving.is_none_or(|l| t - l < look.out()));
        n
    }

    /// A card that is not leaving.
    fn live(&mut self, id: u64) -> Option<&mut Card> {
        self.cards.iter_mut().find(|c| c.id == id && c.leaving.is_none())
    }

    fn show(&mut self, note: Notification, picture: Option<Image>, reminder: bool, t: Time, h: &mut Happened) {
        h.shown.push((note.clone(), reminder));
        self.cards.push(Card { id: self.next_id, note, picture, born: t, leaving: None, choosing: false, reminder });
        self.next_id += 1;
        // Too many to show: the oldest that is not already going goes.
        let staying: Vec<usize> = (0..self.cards.len()).filter(|i| self.cards[*i].leaving.is_none()).collect();
        for i in staying.iter().take(staying.len().saturating_sub(MOST)) {
            self.cards[*i].leaving = Some(t);
        }
    }

    fn dismiss(&mut self, id: u64, t: Time) {
        if let Some(c) = self.live(id) {
            c.leaving = Some(t);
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
        let next = n.cards.iter().filter(|c| c.leaving.is_none() && !c.choosing).map(|c| c.born + look.stay).min_by(f64::total_cmp);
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
    /// which way scrolling turns.
    services: bool,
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
    /// Tiling has been turned on, or off.
    Tiling(bool),
    /// Something asked of the tiling by name, as its keys ask.
    Tile(windows::Action),
    /// The window of the app of this name has taken the keyboard.
    Focused(String),
}

/// What NeoShell can be asked to do by name: from a key in its settings
/// file, a hook, or `neo run shell.…`.
fn commands() -> Commands<Msg> {
    use windows::Action::*;
    let tile = |action| move || Msg::Tile(action);
    Commands::new("neo-shell", "shell")
        .with("notify", "TITLE [BODY]", "Shows a notification with TITLE, and BODY under it if given.", |a| Ok(Msg::Notify(Notification::new(a.text(0)?, a.optional(1, Args::text)?.unwrap_or_default()), None)))
        .add("tiling.focus-next", "Gives the keyboard to the next tiled window.", tile(FocusNext))
        .add("tiling.focus-previous", "Gives the keyboard to the tiled window before.", tile(FocusPrevious))
        .add("tiling.make-main", "Makes the window that has the keyboard the main one; if it is, the next one.", tile(Promote))
        .add("tiling.grow", "Gives the main windows more of the screen.", tile(Grow))
        .add("tiling.shrink", "Gives the main windows less of the screen.", tile(Shrink))
        .add("tiling.more-main", "Makes one more window a main one.", tile(MoreMasters))
        .add("tiling.fewer-main", "Makes one fewer window a main one.", tile(FewerMasters))
        .add("tiling.next-layout", "Changes to the next layout.", tile(NextLayout))
        .add("tiling.float", "Lets the window that has the keyboard float, or tiles it again.", tile(ToggleFloat))
        .add("tiling.retile", "Puts every tiled window back where its layout says.", tile(Retile))
        .event("notified", "title, body, path", "A notification was shown; path is the file it is about, if any.")
        .event("reminded", "title, body, path", "A notification put aside was shown again, its time having come.")
        .event("put-aside", "title, seconds", "A notification was put aside, to be shown again in so many seconds.")
        .event("tiling", "on", "Tiling was turned on, or off.")
        .event("focused", "app", "The window of another app took the keyboard, while windows are tiled.")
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
    let small = if picture.width().max(picture.height()) > THUMB_SIDE { picture.thumbnail(THUMB_SIDE, THUMB_SIDE) } else { picture }.into_rgba8();
    let (w, h) = small.dimensions();
    Some((w, h, small.into_raw()))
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
        Self { desktop: Desktop::load(), notes: Notes::default(), kept_in, wall: Behavior::from_sample(Wall), services: !cfg!(test) }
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

impl Reactive for Shell {
    type Message = Msg;
    type Handle = Running;

    fn build(self, io: Inputs<Msg>) -> (Outputs<Msg>, Running) {
        let Shell { desktop, mut notes, kept_in, wall, services } = self;
        // Those set before, with any whose time came while this was not
        // running: they are shown as it starts.
        if let Some(path) = &kept_in {
            notes.reminders = reminders::load(path);
        }
        let shared = Shared::with(&io, desktop, commands(), frp::Event::never());
        let look = shared.desktop.map(Look::of);
        let proxy = io.started.map(Some).hold(None);
        let window = WindowSettings { size: size(notes.cards.len()), min_size: None, resizable: false, app_id: Some("org.neo.Shell".into()), skip_taskbar: true, ..Default::default() };

        // What happens to the notifications, each with its moment, folded
        // into the notes; and what each did, worked out from the notes
        // just before it.
        let changes = io.ui.snapshot(&proxy, |m, p| Change::of(m, p.is_some())).filter_map(|c| c).merge(&io.started.map(|_| Change::Wake { pictures: true }));
        let context = io.time.zip(&wall, |t, w| (t, w)).zip(&look, |(t, w), look| (t, w, look));
        let steps = changes.snapshot(&context, |change, (t, wall, look)| Step { change, t, wall, look });
        let notes = steps.fold(notes, |n, s| n.after(&s).0);
        let happened = steps.snapshot(&notes, |s, n| n.after(&s).1);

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

        // Notifications from other apps, read as it starts.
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
        let count = notes.zip(&look, |n, l| (n, l)).zip(&io.time, |(n, look), t| n.settled(t, look).cards.len());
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
    if c.choosing {
        // In place of what it says: when to say it again.
        let choices = Later::ALL.iter().fold(row().spacing(4.0), |r, l| r.push(Button::new(text(l.label()).role(TextRole::Caption)).kind(ButtonKind::Ghost).padding([8.0, 3.0]).radius(6.0).on_press(Msg::Later(c.id, *l))));
        words = words.push(text("Remind me in").role(TextRole::Caption).tone(Tone::Muted).no_wrap()).push(Space::new(0.0, 4.0)).push(choices);
    } else if !c.note.body.is_empty() {
        // Written as a link where clicking the card opens the file.
        words = words.push(text(c.note.body.clone()).role(TextRole::Caption).tone(if c.note.open.is_some() { Tone::Accent } else { Tone::Muted }).no_wrap());
    }
    if c.note.reveal.is_some() && !c.choosing {
        let link = row().spacing(5.0).align(Align::Center).push(icon(icons::FOLDER_OPEN).size(13.0)).push(text("Show in Files").role(TextRole::Caption));
        words = words.push(Space::new(0.0, 4.0)).push(Button::new(link).kind(ButtonKind::Ghost).padding([8.0, 3.0]).radius(6.0).on_press(Msg::Reveal(c.id)));
    }
    let mut body = row().spacing(12.0).align(Align::Center).width(Length::Fill);
    if let Some(p) = &c.picture {
        body = body.push(container(picture(p).fit(Fit::Cover).width(52.0).height(52.0)).width(52.0).height(52.0));
    }
    let later = icon_button(icons::ALARM_CLOCK, 24.0).kind(if c.choosing { ButtonKind::Raised } else { ButtonKind::Ghost }).on_press(Msg::Choose(c.id));
    body = body.push(words).push(row().spacing(2.0).push(later).push(icon_button(icons::X, 24.0).kind(ButtonKind::Ghost).on_press(Msg::Dismiss(c.id))));
    let inside: Element<Msg> = container(body).height(CARD_H - 40.0).align_y(Align::Center).into();
    // The card itself opens the file, anywhere its buttons are not.
    let id = c.id;
    let inside = if c.note.open.is_some() && !c.choosing { mouse_area(inside).on_press(move || Msg::Open(id)).into() } else { inside };
    container(neo_desktop::ui::sheet(inside, CARD_W)).height(CARD_H).into()
}

/// The keys that work the tiling, each with Control and Option: in the
/// order of `neo_desktop::tiling::KEYS`, which says what they do.
fn tiling_keys() -> [(HotKey, windows::Action); 10] {
    use windows::Action::*;
    [(Code::KeyJ, FocusNext), (Code::KeyK, FocusPrevious), (Code::Enter, Promote), (Code::KeyL, Grow), (Code::KeyH, Shrink), (Code::Period, MoreMasters), (Code::Comma, FewerMasters), (Code::Space, NextLayout), (Code::KeyF, ToggleFloat), (Code::KeyR, Retile)].map(|(code, action)| (HotKey::new(Some(HotMods::CONTROL | HotMods::ALT), code), action))
}

/// Keeps NeoShell starting at login, for an installed copy, so that
/// notifications have somewhere to go.
fn keep_at_startup() {
    let installed = std::env::current_exe().is_ok_and(|p| !p.components().any(|c| c.as_os_str() == "target"));
    let Ok(program) = std::env::current_exe() else { return };
    let entry = neo_desktop::autostart::Entry { id: "org.neo.Shell", name: "NeoShell", program: &program, args: &[] };
    // Unless the user has said that it is not to, in Settings or in `neo.toml`.
    match (installed, neo_desktop::autostart::declined(entry.id), neo_desktop::autostart::is_enabled(&entry)) {
        (true, false, false) => drop(neo_desktop::autostart::enable(&entry)),
        (true, true, true) => drop(neo_desktop::autostart::disable(&entry)),
        _ => {}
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
        let size = size(notes.settled(at, look).cards.len());
        let mut h = harness_at(Shell { desktop, notes, kept_in: None, wall: Behavior::from_sample(Wall), services: false }, size, at);
        let path = dir.join(format!("{name}.png"));
        h.save_png(&path, 2.0).expect("write png");
        println!("wrote {}", path.display());
    }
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
}
