//! The app's live room driver: a joined session over a socket, ticked by the application.
//!
//! The in-process [`super::Room`] is the authoritative room for tests and for the single-user
//! participants pane. When the cabinet embeds DeckCraft (`?host=parent`), the host bridge hands
//! the app a [`HostSession`] instead: this module turns it into a transport [`Client`] over a
//! socket, announces the reader's state only when it changes, and reads the room on a fixed
//! cadence. The pump is time-free — the caller passes the elapsed time — so the desktop and the
//! browser run the same driver and its tests never sleep.
//!
//! Nothing here changes the wire or the adapter's envelope: the feed is the adapter's existing
//! `Client`, and the presence kinds are the ones the in-process room already projects. A
//! single-user app has no session, no pump, and its participants pane stays exactly as it was.

use std::collections::BTreeMap;
use std::time::Duration;

use deckcraft_collab_adapter::{Client, ClientEvent, Endpoint, Link, LinkEvent, PresenceFrame, PresenceKind, Role, Status, Token};
use deckcraft_engine::{DocState, Target};
use deckcraft_ui_egui::SlideApp;
use deckcraft_ui_egui::collab::HostSession;
use deckcraft_ui_egui::presence::{LinkState, Participant, ParticipantRole, PresenceView};
use egui::Color32;
use serde_json::{Value, json};

/// How often the room is read while the reader's state has not moved. Presence is ephemeral and
/// never journaled, so a quarter of a second is fresh enough and cheap without a push transport.
pub const ROOM_INTERVAL: Duration = Duration::from_millis(250);

/// One participant the room knows, in the app's own vocabulary.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomRow {
    pub actor: String,
    pub name: String,
    pub role: ParticipantRole,
    /// The 0-based slide the participant is on, when it has published one.
    pub slide: Option<u64>,
    pub shapes: Vec<u32>,
    pub cursor: Option<Cursor>,
}

/// The text caret one participant published, in slide coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cursor {
    pub slide: u64,
    pub x: f64,
    pub y0: f64,
    pub y1: f64,
}

/// The local state a tick announces. Publishing is change-gated on it, so a still reader costs
/// nothing; a slide turn, a selection change or a caret move is one presence frame.
#[derive(Clone, Debug, PartialEq)]
pub struct State {
    pub slide: u64,
    pub shapes: Vec<u32>,
    pub cursor: Option<Cursor>,
}

/// The room as the transport sees it, for the participants pane.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomSnapshot {
    pub me: RoomRow,
    pub peers: Vec<RoomRow>,
    pub version: u64,
}

/// What a joined session owes the driver.
pub trait RoomFeed {
    /// The local participant the row shows before the first room read.
    fn local(&self) -> RoomRow;

    /// The transport's connection state, which the pane's status line shows.
    fn status(&self) -> Status;

    /// Advance the socket: dial, retry, and drain the frames that arrived since the last tick.
    fn drive(&mut self, elapsed_ms: u64) -> Result<(), String>;

    /// Publish the local state. The caller has already checked that it changed.
    fn publish(&mut self, state: &State) -> Result<(), String>;

    /// Everybody's latest presence, the local participant excluded.
    fn read_room(&self) -> Result<RoomSnapshot, String>;
}

/// What one tick did.
#[derive(Debug, Default)]
pub struct Step {
    /// The local state was published: the reader turned a page, moved the selection or the caret.
    pub published: bool,
    /// The room when the read interval elapsed, or why the read (or a publish) failed. A failed
    /// publish is reported here so the pane says why instead of claiming `Synced`.
    pub room: Option<Result<RoomSnapshot, String>>,
    /// The transport's state after the tick; the app maps it to `LinkState`.
    pub status: Option<Status>,
}

/// The live room of one open document: a joined session, its read cadence and the last state it
/// announced.
pub struct RoomPump {
    feed: Box<dyn RoomFeed>,
    since_room: Duration,
    state: Option<State>,
}

impl RoomPump {
    /// Drive `feed`. The first tick reads the room at once, because the interval starts due.
    pub fn new(feed: Box<dyn RoomFeed>) -> Self {
        Self { feed, since_room: ROOM_INTERVAL, state: None }
    }

    /// Advance by `elapsed`: drive the socket, publish `state` if it changed, and read the room
    /// when the interval is due. A publish failure stops the read and comes back in `Step::room`,
    /// so the caller can show it rather than let the pane stay `Synced`.
    pub fn tick(&mut self, elapsed: Duration, state: State) -> Step {
        let mut step = Step::default();
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        if let Err(reason) = self.feed.drive(elapsed_ms) {
            step.status = Some(Status::Error { message: reason.clone(), retryable: true });
            step.room = Some(Err(reason));
            return step;
        }
        self.since_room = self.since_room.saturating_add(elapsed);
        let due = self.since_room >= ROOM_INTERVAL;
        if due {
            self.since_room = Duration::ZERO;
        }
        if self.state.as_ref() != Some(&state) {
            match self.feed.publish(&state) {
                Ok(()) => {
                    self.state = Some(state.clone());
                    step.published = true;
                }
                Err(reason) => {
                    step.status = Some(Status::Error { message: reason.clone(), retryable: true });
                    step.room = Some(Err(reason));
                    return step;
                }
            }
        }
        if due {
            step.room = Some(self.feed.read_room().map(|room| with_local_state(room, &state)));
        }
        step.status = Some(self.feed.status());
        step
    }
}

/// The socket half of the feed: the adapter's client and the link it writes to.
pub struct ClientFeed {
    client: Client,
    link: Box<dyn Link>,
    actor: String,
    name: String,
    role: ParticipantRole,
    now: u64,
    at: u64,
    started: bool,
    version: u64,
}

impl ClientFeed {
    /// Dial the session's url through `link` and claim the session's identity.
    pub fn connect(session: &HostSession, link: Box<dyn Link>) -> Self {
        let actor = session.local_actor();
        let endpoint = Endpoint::new(session.ws_url.clone(), Token::new(&session.token), actor.clone(), session.session_id.clone());
        Self {
            client: Client::new(endpoint),
            link,
            actor,
            name: session.display_name(),
            role: session.role,
            now: 0,
            at: 0,
            started: false,
            version: 0,
        }
    }

    fn send(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.link.send(bytes).map_err(|error| error.to_string())
    }

    /// Fold the client's events into the driver's own identity and version.
    fn drain_events(&mut self) {
        for event in self.client.take_events() {
            match event {
                ClientEvent::Ready { actor, role, version, .. } => {
                    self.actor = actor;
                    self.role = panel_role(role);
                    self.version = version;
                }
                ClientEvent::Welcome { version, .. } | ClientEvent::Applied { version, .. } | ClientEvent::Apply { version, .. } => {
                    self.version = version.max(self.version);
                }
                _ => {}
            }
        }
    }
}

impl RoomFeed for ClientFeed {
    fn local(&self) -> RoomRow {
        RoomRow { actor: self.actor.clone(), name: self.name.clone(), role: self.role, slide: None, shapes: Vec::new(), cursor: None }
    }

    fn status(&self) -> Status {
        self.client.status().clone()
    }

    fn drive(&mut self, elapsed_ms: u64) -> Result<(), String> {
        self.now = self.now.saturating_add(elapsed_ms);
        if !self.started {
            self.started = true;
            if let Some(auth) = self.client.begin().map_err(|error| error.to_string())? {
                self.send(auth)?;
            }
        }
        if let Some(auth) = self.client.tick(self.now).map_err(|error| error.to_string())? {
            self.send(auth)?;
        }
        while let Some(event) = self.link.poll() {
            match event {
                LinkEvent::Open => {
                    if let Some(auth) = self.client.begin().map_err(|error| error.to_string())? {
                        self.send(auth)?;
                    }
                }
                LinkEvent::Bytes(bytes) => {
                    let replies = self.client.receive(&bytes, self.now).map_err(|error| error.to_string())?;
                    for reply in replies {
                        self.send(reply)?;
                    }
                }
                LinkEvent::Closed { reason } => self.client.disconnect(reason, self.now),
            }
        }
        self.drain_events();
        Ok(())
    }

    fn publish(&mut self, state: &State) -> Result<(), String> {
        self.at = self.at.saturating_add(1);
        let frame = state_frame(&self.actor, state, self.at);
        let Some(bytes) = self.client.publish(frame).map_err(|error| error.to_string())? else {
            return Ok(());
        };
        self.send(bytes)?;
        self.drain_events();
        Ok(())
    }

    fn read_room(&self) -> Result<RoomSnapshot, String> {
        let mut peers: BTreeMap<String, RoomRow> = BTreeMap::new();
        for entry in self.client.presence().latest() {
            if entry.actor == self.actor {
                continue;
            }
            let row = peers.entry(entry.actor.clone()).or_insert_with(|| RoomRow {
                actor: entry.actor.clone(),
                name: entry.actor.clone(),
                role: ParticipantRole::Participant,
                slide: None,
                shapes: Vec::new(),
                cursor: None,
            });
            match entry.kind {
                PresenceKind::Slide => row.slide = entry.value.as_u64(),
                PresenceKind::Shapes => row.shapes = shapes_of(&entry.value),
                PresenceKind::Cursor => row.cursor = cursor_of(&entry.value),
                PresenceKind::Viewport => {}
            }
        }
        Ok(RoomSnapshot { me: self.local(), peers: peers.into_values().collect(), version: self.version })
    }
}

/// A live room opened from the host bridge's session: the session, its pump and the document it
/// belongs to. A replaced document closes it; a new session reconnects.
pub struct Live {
    uid: u64,
    pump: RoomPump,
}

impl Live {
    /// Dial the session's sync server. A refused url or a session that cannot open is reported to
    /// the caller, which puts it in the status bar instead of claiming the room is live.
    pub fn open(session: &HostSession, uid: u64) -> Result<Self, String> {
        let link = deckcraft_collab_adapter::WsLink::connect(&session.ws_url).map_err(|error| error.to_string())?;
        let feed = ClientFeed::connect(session, Box::new(link));
        Ok(Self { uid, pump: RoomPump::new(Box::new(feed)) })
    }

    /// The document the room belongs to.
    pub fn uid(&self) -> u64 {
        self.uid
    }

    /// Advance the room by `elapsed` and announce `state` when it changed.
    pub fn tick(&mut self, elapsed: Duration, state: State) -> Step {
        self.pump.tick(elapsed, state)
    }
}

/// The host bridge's session from the desktop environment. The cabinet's desktop wrapper passes
/// the same object the iframe receives in `deckcraft:session`; a plain launch has none.
#[cfg(not(target_arch = "wasm32"))]
pub fn env_session() -> Option<HostSession> {
    let raw = std::env::var("DECKCRAFT_COLLAB_SESSION").ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    HostSession::parse(&value).ok()
}

/// The local state of the document in front of the user, as the pump announces it.
pub fn state_of(app: &SlideApp) -> Option<State> {
    let document = app.session.active()?;
    Some(state_from(document))
}

fn state_from(document: &DocState) -> State {
    let slide = document.selection.slide as u64;
    let shapes =
        if document.selection.target == Target::Slides { document.selection.shapes.iter().map(|shape| shape.0).collect() } else { Vec::new() };
    let cursor = document
        .selection
        .text
        .as_ref()
        .and_then(|text| deckcraft_engine::cmd::text::caret_line(document, text))
        .map(|(top, bottom)| Cursor { slide, x: top.x, y0: top.y, y1: bottom.y });
    State { slide, shapes, cursor }
}

fn state_frame(actor: &str, state: &State, at: u64) -> PresenceFrame {
    let mut entries = vec![entry(actor, PresenceKind::Slide, json!(state.slide), at), entry(actor, PresenceKind::Shapes, json!(state.shapes), at)];
    let cursor = state.cursor.map(|cursor| json!({"slide": cursor.slide, "x": cursor.x, "y0": cursor.y0, "y1": cursor.y1})).unwrap_or(Value::Null);
    entries.push(entry(actor, PresenceKind::Cursor, cursor, at));
    PresenceFrame { entries, removed: Vec::new() }
}

fn entry(actor: &str, kind: PresenceKind, value: Value, at: u64) -> deckcraft_collab_adapter::PresenceEntry {
    deckcraft_collab_adapter::PresenceEntry { actor: actor.to_owned(), kind, value, at }
}

fn shapes_of(value: &Value) -> Vec<u32> {
    value.as_array().map(|ids| ids.iter().filter_map(|id| id.as_u64().and_then(|id| u32::try_from(id).ok())).collect()).unwrap_or_default()
}

fn cursor_of(value: &Value) -> Option<Cursor> {
    let object = value.as_object()?;
    Some(Cursor {
        slide: object.get("slide")?.as_u64()?,
        x: object.get("x")?.as_f64()?,
        y0: object.get("y0")?.as_f64()?,
        y1: object.get("y1")?.as_f64()?,
    })
}

/// The room a tick read, with the local row filled from the state just announced.
fn with_local_state(mut room: RoomSnapshot, state: &State) -> RoomSnapshot {
    room.me.slide = Some(state.slide);
    room.me.shapes = state.shapes.clone();
    room.me.cursor = state.cursor;
    room
}

/// The participants pane's projection of a transport room. Adapter-free, like the pane itself.
pub fn view(session: &HostSession, room: &RoomSnapshot, status: LinkState) -> PresenceView {
    let mut participants = Vec::with_capacity(1 + room.peers.len());
    participants.push(participant_of(&room.me, true));
    for peer in &room.peers {
        participants.push(participant_of(peer, false));
    }
    PresenceView {
        enabled: true,
        status,
        version: room.version,
        may_write: session.role != ParticipantRole::Viewer,
        me: Some(session.local_actor()),
        participants,
        marks: Vec::new(),
    }
}

fn participant_of(row: &RoomRow, me: bool) -> Participant {
    Participant {
        actor: row.actor.clone(),
        name: row.name.clone(),
        role: row.role,
        color: color_for(&row.actor),
        slide: row.slide.map(|slide| slide as usize + 1),
        focus: focus_of(row, me),
    }
}

fn focus_of(row: &RoomRow, _me: bool) -> Option<String> {
    if row.cursor.is_some() {
        return Some("Editing text".into());
    }
    match row.shapes.len() {
        0 => None,
        1 => Some("1 shape selected".into()),
        n => Some(format!("{n} shapes selected")),
    }
}

/// The adapter's role in the pane's vocabulary.
pub fn panel_role(role: Role) -> ParticipantRole {
    match role {
        Role::Owner => ParticipantRole::Owner,
        Role::Editor => ParticipantRole::Editor,
        Role::Viewer => ParticipantRole::Viewer,
    }
}

/// The transport's link status in the pane's own vocabulary. A reconnect and a fatal error both
/// leave the room readable; only `Closed` means collaboration is off for this document.
pub fn link_state(status: &Status) -> LinkState {
    match status {
        Status::Connecting => LinkState::Connecting,
        Status::Synced => LinkState::Synced,
        Status::Syncing => LinkState::Syncing,
        Status::Offline { .. } => LinkState::Offline,
        Status::Error { .. } => LinkState::Error,
        Status::Closed => LinkState::Off,
    }
}

/// FNV-1a over the actor id, so a peer's colour is a property of who they are.
fn color_for(actor: &str) -> Color32 {
    const COLORS: [Color32; 6] = [
        Color32::from_rgb(0x3b, 0x82, 0xf6),
        Color32::from_rgb(0xe1, 0x4a, 0x9c),
        Color32::from_rgb(0x0f, 0x9f, 0x8f),
        Color32::from_rgb(0xd9, 0x77, 0x06),
        Color32::from_rgb(0x8b, 0x5c, 0xf6),
        Color32::from_rgb(0x16, 0xa3, 0x4a),
    ];
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in actor.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    COLORS[(hash % COLORS.len() as u64) as usize]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, VecDeque};
    use std::rc::Rc;

    use deckcraft_collab_adapter::{
        APP, Audience, AuthError, Authenticator, Claims, Host, LinkError, LockTable, RoomServer, Session as CollabSession, Token, WireError,
    };
    use deckcraft_engine::Session as Engine;

    use super::*;

    const DOC: &str = "deck-live";

    struct Tokens;

    impl Authenticator for Tokens {
        fn identify(&self, token: &Token, _now: u64) -> Result<Claims, AuthError> {
            let (sub, role) = match token.expose() {
                "ada-token" => ("ada@example.com", Role::Editor),
                "bo-token" => ("bo@example.com", Role::Editor),
                _ => return Err(AuthError::invalid("unknown token")),
            };
            Ok(Claims { sub: sub.into(), app: APP.into(), doc: DOC.into(), role, sid: "sid".into(), exp: u64::MAX })
        }
    }

    type Hub = Rc<RefCell<MockHub>>;

    /// The in-process channel two clients share: a real `RoomServer` over a real `Host`, routing
    /// the same bytes a socket would carry. This is the app test's MockHub.
    struct MockHub {
        server: RoomServer<Tokens>,
        queues: BTreeMap<String, VecDeque<Vec<u8>>>,
        now: u64,
    }

    impl MockHub {
        fn new() -> Hub {
            let mut engine = Engine::with_new();
            engine.execute("file.new", &json!({})).expect("a presentation");
            let session = CollabSession::new(engine).expect("the room session");
            let hub = MockHub { server: RoomServer::new(Host::new(session, LockTable::new(30)), Tokens, APP, DOC), queues: BTreeMap::new(), now: 0 };
            Rc::new(RefCell::new(hub))
        }

        fn deliver(&mut self, from: &str, bytes: &[u8]) -> Result<(), WireError> {
            let deliveries =
                if self.server.has_peer(from) { self.server.receive(from, bytes, self.now)? } else { self.server.accept(bytes, self.now)? };
            for delivery in deliveries {
                match delivery.to {
                    Audience::One(client) => self.push(&client, delivery.bytes),
                    Audience::AllExcept(author) => {
                        let ids: Vec<String> = self.queues.keys().filter(|id| *id != &author).cloned().collect();
                        for id in ids {
                            self.push(&id, delivery.bytes.clone());
                        }
                    }
                    Audience::All => {
                        let ids: Vec<String> = self.queues.keys().cloned().collect();
                        for id in ids {
                            self.push(&id, delivery.bytes.clone());
                        }
                    }
                }
            }
            Ok(())
        }

        fn push(&mut self, id: &str, bytes: Vec<u8>) {
            self.queues.entry(id.to_owned()).or_default().push_back(bytes);
        }
    }

    struct ChannelLink {
        id: String,
        hub: Hub,
    }

    impl Link for ChannelLink {
        fn send(&mut self, bytes: Vec<u8>) -> Result<(), LinkError> {
            self.hub.borrow_mut().deliver(&self.id, &bytes).map_err(|error| LinkError::Io(error.to_string()))
        }

        fn poll(&mut self) -> Option<LinkEvent> {
            self.hub.borrow_mut().queues.get_mut(&self.id).and_then(VecDeque::pop_front).map(LinkEvent::Bytes)
        }

        fn close(&mut self) {}
    }

    fn session(token: &str, actor: &str, name: &str) -> HostSession {
        HostSession::from_parts(DOC, "ws://mock/ws", token, "editor", Some(actor.into()), Some(name.into())).expect("a session")
    }

    fn feed(hub: &Hub, token: &str, actor: &str, name: &str) -> ClientFeed {
        let session = session(token, actor, name);
        ClientFeed::connect(&session, Box::new(ChannelLink { id: actor.into(), hub: Rc::clone(hub) }))
    }

    fn still(slide: u64) -> State {
        State { slide, shapes: Vec::new(), cursor: None }
    }

    #[test]
    fn two_clients_fill_the_room_and_a_state_change_reaches_the_peer() {
        let hub = MockHub::new();
        let mut bo = feed(&hub, "bo-token", "bo@example.com", "Bo");
        bo.drive(0).expect("bo connects");
        let mut ada = RoomPump::new(Box::new(feed(&hub, "ada-token", "ada@example.com", "Ada")));

        // Bo publishes his page; Ada's first tick announces her own and reads the room at once.
        bo.publish(&still(2)).expect("bo's page publishes");
        bo.drive(0).expect("bo drains the fan-out");
        let step = ada.tick(Duration::ZERO, still(0));
        assert!(step.published, "the first tick announces Ada's page");
        let room = step.room.expect("the first tick reads").expect("the room reads");
        assert_eq!(room.me.name, "Ada");
        assert_eq!(room.peers.iter().map(|peer| peer.name.as_str()).collect::<Vec<_>>(), vec!["bo@example.com"]);
        assert_eq!(room.peers[0].slide, Some(2), "Bo's page is in Ada's room");
        assert!(matches!(step.status, Some(Status::Synced)));

        // Bo reads Ada's first page after draining her frame.
        bo.drive(0).expect("bo drains");
        let room = bo.read_room().expect("bo's room reads");
        assert_eq!(room.peers[0].slide, Some(0), "Ada's page reached Bo");

        // Inside the interval nothing is re-published and nothing is read.
        let step = ada.tick(Duration::from_millis(10), still(0));
        assert!(!step.published && step.room.is_none(), "a still reader costs nothing");

        // A page turn publishes once and the peer's room follows.
        let step = ada.tick(Duration::from_millis(10), still(1));
        assert!(step.published, "the page turn is announced");
        bo.drive(0).expect("bo drains");
        assert_eq!(bo.read_room().expect("bo's room reads").peers[0].slide, Some(1), "the page turn reached Bo");

        // The same page again is not announced; the interval elapsing reads the room.
        let step = ada.tick(Duration::from_millis(10), still(1));
        assert!(!step.published);
        let step = ada.tick(ROOM_INTERVAL, still(1));
        assert!(step.room.is_some(), "the cadence reads the room again");
    }

    #[test]
    fn a_selection_travels_as_presence_without_moving_the_version() {
        let hub = MockHub::new();
        let mut bo = feed(&hub, "bo-token", "bo@example.com", "Bo");
        bo.drive(0).expect("bo connects");
        let mut ada = RoomPump::new(Box::new(feed(&hub, "ada-token", "ada@example.com", "Ada")));
        ada.tick(Duration::ZERO, still(0));

        let selected = State { slide: 0, shapes: vec![7, 9], cursor: None };
        let step = ada.tick(Duration::ZERO, selected);
        assert!(step.published, "a selection is a state change");
        bo.drive(0).expect("bo drains");
        let room = bo.read_room().expect("bo's room reads");
        assert_eq!(room.peers[0].shapes, vec![7, 9]);
        assert_eq!(room.version, 0, "presence never moves the room version");
    }

    #[test]
    fn a_failed_publish_is_reported_in_the_link_state() {
        /// A feed whose socket is live but whose write fails: the pump must surface that instead
        /// of leaving the pane claim `Synced`.
        struct FailingFeed;
        impl RoomFeed for FailingFeed {
            fn local(&self) -> RoomRow {
                RoomRow {
                    actor: "ada@example.com".into(),
                    name: "Ada".into(),
                    role: ParticipantRole::Editor,
                    slide: None,
                    shapes: Vec::new(),
                    cursor: None,
                }
            }
            fn status(&self) -> Status {
                Status::Synced
            }
            fn drive(&mut self, _elapsed_ms: u64) -> Result<(), String> {
                Ok(())
            }
            fn publish(&mut self, _state: &State) -> Result<(), String> {
                Err("the socket dropped".into())
            }
            fn read_room(&self) -> Result<RoomSnapshot, String> {
                Ok(RoomSnapshot { me: self.local(), peers: Vec::new(), version: 0 })
            }
        }

        let mut pump = RoomPump::new(Box::new(FailingFeed));
        let step = pump.tick(Duration::ZERO, still(0));
        assert!(matches!(step.status, Some(Status::Error { retryable: true, .. })), "the publish failure is the link state");
        assert!(matches!(step.room, Some(Err(_))), "the reason reaches the pane");
        assert!(!step.published, "a refused publish is not remembered as announced");
    }
}
